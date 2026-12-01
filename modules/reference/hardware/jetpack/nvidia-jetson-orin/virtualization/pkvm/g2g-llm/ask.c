// SPDX-FileCopyrightText: 2022-2026 TII (SSRC) and the Ghaf contributors
// SPDX-License-Identifier: Apache-2.0
//
// g2g-llm-ask: ask the LLM of the GPU VM over libg2g. Prints the answer as it
// is generated, and the timings on stderr.
//
//   g2g-llm-ask [-m image-or-video] [-n max-tokens] [-s server] [-p peers] prompt...
#define _GNU_SOURCE
#include <errno.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#include "g2g.h"
#include "proto.h"

#define CONNECT_MS	10000
#define SEND_MS		30000
#define ANSWER_MS	300000	/* reading a long video can take a while */

static int read_file(const char *path, uint8_t **buf, size_t *len)
{
	FILE *f = fopen(path, "rb");
	long n;

	if (!f)
		return -errno;
	if (fseek(f, 0, SEEK_END) || (n = ftell(f)) < 0 || fseek(f, 0, SEEK_SET)) {
		fclose(f);
		return -EIO;
	}
	if ((unsigned long)n > LLM_MAX_MEDIA) {
		fclose(f);
		return -EFBIG;
	}
	*buf = malloc(n ? n : 1);
	if (!*buf || fread(*buf, 1, n, f) != (size_t)n) {
		fclose(f);
		return -EIO;
	}
	fclose(f);
	*len = n;
	return 0;
}

static int send_all(struct g2g_chan *c, const uint8_t *p, size_t len)
{
	size_t max = g2g_chan_max_record(c);

	while (len) {
		size_t n = len < max ? len : max;
		int ret = g2g_chan_send(c, p, n, SEND_MS);

		if (ret)
			return ret;
		p += n;
		len -= n;
	}
	return 0;
}

/* Sends one request and prints the answer; returns the server's status. */
static int ask(struct g2g_chan *c, const char *prompt, const uint8_t *media, size_t mlen,
	       uint32_t max_tokens)
{
	struct llm_req req = { .max_tokens = max_tokens, .prompt_len = strlen(prompt),
			       .media_len = mlen };
	uint8_t *buf = malloc(G2G_MAX_RECORD);
	int ret;

	if (!buf)
		return -ENOMEM;
	memcpy(req.magic, LLM_MAGIC, 8);
	ret = g2g_chan_send(c, &req, sizeof(req), SEND_MS);
	if (!ret)
		ret = g2g_chan_send(c, prompt, req.prompt_len, SEND_MS);
	if (!ret)
		ret = send_all(c, media, mlen);
	if (ret)
		goto out;

	for (;;) {
		ssize_t r = g2g_chan_recv(c, buf, G2G_MAX_RECORD, ANSWER_MS);
		struct llm_done done;

		if (r < 1) {
			ret = r < 0 ? (int)r : -EPROTO;
			break;
		}
		if (buf[0] == REC_TEXT) {
			fwrite(buf + 1, 1, r - 1, stdout);
			fflush(stdout);
		} else if (buf[0] == REC_ERROR) {
			fprintf(stderr, "error: %.*s\n", (int)(r - 1), buf + 1);
		} else if (buf[0] == REC_END && r == 1 + (ssize_t)sizeof(done)) {
			memcpy(&done, buf + 1, sizeof(done));
			putchar('\n');
			if (!done.status)
				fprintf(stderr, "[%u prompt tokens in %u ms, %u generated in %u ms, "
					"%.1f tokens/s]\n", done.n_prompt, done.prompt_ms,
					done.n_gen, done.gen_ms,
					done.gen_ms ? done.n_gen * 1e3 / done.gen_ms : 0.0);
			ret = done.status;
			break;
		} else {
			ret = -EPROTO;
			break;
		}
	}
out:
	free(buf);
	return ret;
}

static int usage(void)
{
	fprintf(stderr, "usage: g2g-llm-ask [-m image-or-video] [-n max-tokens] [-s server] "
			"[-p peers] prompt...\n");
	return 2;
}

#ifdef G2G_LLM_TEST
int llm_ask_main(int argc, char **argv)
#else
int main(int argc, char **argv)
#endif
{
	const char *peers = G2G_PEERS_DEFAULT, *server = LLM_SERVER, *media_path = NULL;
	uint32_t max_tokens = LLM_DEFAULT_TOKENS;
	uint8_t *media = NULL;
	size_t mlen = 0, plen = 0;
	char *prompt;
	struct g2g *g;
	struct g2g_chan *c;
	int opt, ret;

	optind = 1;
	while ((opt = getopt(argc, argv, "m:n:s:p:")) != -1) {
		switch (opt) {
		case 'm': media_path = optarg; break;
		case 'n': max_tokens = strtoul(optarg, NULL, 0); break;
		case 's': server = optarg; break;
		case 'p': peers = optarg; break;
		default: return usage();
		}
	}
	if (optind >= argc)
		return usage();
	for (int i = optind; i < argc; i++)
		plen += strlen(argv[i]) + 1;
	prompt = malloc(plen);
	if (!prompt)
		return 1;
	prompt[0] = 0;
	for (int i = optind; i < argc; i++) {
		if (i > optind)
			strcat(prompt, " ");
		strcat(prompt, argv[i]);
	}
	if (media_path) {
		ret = read_file(media_path, &media, &mlen);
		if (ret) {
			fprintf(stderr, "%s: %s\n", media_path, strerror(-ret));
			return 1;
		}
	}

	ret = g2g_open(&g, peers);
	if (ret) {
		fprintf(stderr, "g2g_open: %s\n", strerror(-ret));
		return 1;
	}
	ret = g2g_chan_connect(g, server, LLM_PAGES, &c, CONNECT_MS);
	if (ret) {
		fprintf(stderr, "no channel to %s: %s\n", server, strerror(-ret));
		g2g_close(g);
		return 1;
	}
	ret = ask(c, prompt, media, mlen, max_tokens);
	if (ret && ret != -EINVAL && ret != -E2BIG && ret != -ENOTSUP)
		fprintf(stderr, "%s\n", strerror(-ret));
	g2g_chan_close(c);
	g2g_close(g);
	free(prompt);
	free(media);
	return ret ? 1 : 0;
}
