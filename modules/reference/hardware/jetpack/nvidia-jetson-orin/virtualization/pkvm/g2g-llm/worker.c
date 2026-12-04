// SPDX-FileCopyrightText: 2022-2026 TII (SSRC) and the Ghaf contributors
// SPDX-License-Identifier: Apache-2.0
//
// g2g-llm-worker: answers the requests of ONE client VM, with its own copy of
// the model on its own CUDA context. One worker per client VM, each a separate
// process under its own user, so no VM's prompts, media or answers share a
// process, an address space or a GPU context with another VM's.
//
//   g2g-llm-worker -n vm -m model.gguf -j mmproj.gguf [-c ctx] [-g gpu-layers]
//                  [-f video-fps] [-s socket]
//
// It never touches g2g: the listener (g2g-llm-listener) owns /dev/pkvm-g2g and
// passes it this VM's sessions over a unix socket (wire.h). Media is untrusted
// and decoded here (stb_image, or an ffmpeg subprocess for video), so run it
// sandboxed.
#define _GNU_SOURCE
#include <errno.h>
#include <getopt.h>
#include <poll.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <unistd.h>

#include "engine.h"
#include "proto.h"
#include "wire.h"

static const char *vm;		/* the client VM this worker serves */
static int sock = -1;
static uint8_t msg[WIRE_MAX];	/* the last message from the listener */
static size_t msg_len, msg_off;

/* --- the socket to the listener ---------------------------------------------------- */

/* Sends a record, split if it is too long for one message. */
static int wsend(char type, const void *data, size_t len)
{
	uint8_t buf[WIRE_MAX];

	do {
		size_t n = len < WIRE_MAX - 1 ? len : WIRE_MAX - 1;

		buf[0] = type;
		memcpy(buf + 1, data, n);
		if (send(sock, buf, n + 1, MSG_NOSIGNAL) != (ssize_t)(n + 1))
			return -ECONNRESET;
		data = (const char *)data + n;
		len -= n;
	} while (len);
	return 0;
}

/* The next message's type, or -1 if the listener is gone. */
static int wrecv(void)
{
	ssize_t r = recv(sock, msg, sizeof(msg), 0);

	if (r <= 0)
		return -1;
	msg_len = r;
	msg_off = 1;
	return msg[0];
}

/*
 * Reads n bytes of what the client sent. -EPIPE: the client is gone;
 * -ECONNRESET: the listener is gone; -EPROTO: a message out of place.
 */
static int read_data(void *dst, size_t n)
{
	while (n) {
		size_t k;

		if (msg_off >= msg_len) {
			int t = wrecv();

			if (t < 0)
				return -ECONNRESET;
			if (t == W_ABORT)
				return -EPIPE;
			if (t != W_DATA)
				return -EPROTO;
			continue;
		}
		k = msg_len - msg_off < n ? msg_len - msg_off : n;
		memcpy(dst, msg + msg_off, k);
		msg_off += k;
		dst = (char *)dst + k;
		n -= k;
	}
	return 0;
}

/* While generating: has the listener said the client is gone? */
static int aborted(void)
{
	struct pollfd p = { .fd = sock, .events = POLLIN };

	while (poll(&p, 1, 0) > 0) {
		int t;

		if (p.revents & (POLLHUP | POLLERR))
			return 1;
		t = wrecv();
		if (t < 0 || t == W_ABORT || t == W_START)
			return 1;
		/* 'D' after the whole request: the client sent too much; ignore it. */
	}
	return 0;
}

/* --- one session -------------------------------------------------------------------- */

static int lost;	/* the listener is gone */

static int emit_text(void *arg, const char *piece, size_t len)
{
	(void)arg;
	if (aborted())
		return 1;
	if (wsend(REC_TEXT, piece, len)) {
		lost = 1;
		return 1;
	}
	return 0;
}

static int end(const struct llm_done *done)
{
	return wsend(REC_END, done, sizeof(*done));
}

static int fail(int status, const char *fmt, ...)
{
	struct llm_done done = { .status = status };
	char m[256];
	va_list ap;

	va_start(ap, fmt);
	vsnprintf(m, sizeof(m), fmt, ap);
	va_end(ap);
	fprintf(stderr, "g2g-llm-worker[%s]: request: %s\n", vm, m);
	if (wsend(REC_ERROR, m, strlen(m)))
		return -ECONNRESET;
	return end(&done);
}

/* Serves one session. Returns -ECONNRESET if the listener is gone. */
static int session(void)
{
	struct llm_req req;
	struct llm_done done = { 0 };
	char *prompt = NULL, err[256] = "";
	uint8_t *media = NULL;
	int ret;

	msg_len = msg_off = 0;
	lost = 0;
	ret = read_data(&req, sizeof(req));
	if (ret)
		goto early;
	if (memcmp(req.magic, LLM_MAGIC, 8))
		return fail(-EPROTO, "not a g2g-llm request");
	if (!req.max_tokens || req.max_tokens > LLM_MAX_TOKENS)
		return fail(-EINVAL, "max_tokens must be 1..%u", LLM_MAX_TOKENS);
	if (!req.prompt_len || req.prompt_len > LLM_MAX_PROMPT)
		return fail(-EINVAL, "the prompt must be 1..%u bytes", LLM_MAX_PROMPT);
	if (req.media_len > LLM_MAX_MEDIA)
		return fail(-EINVAL, "the media must be at most %u bytes", LLM_MAX_MEDIA);

	prompt = malloc(req.prompt_len);
	media = req.media_len ? malloc(req.media_len) : NULL;
	if (!prompt || (req.media_len && !media)) {
		ret = fail(-ENOMEM, "out of memory");
		goto out;
	}
	ret = read_data(prompt, req.prompt_len);
	if (!ret)
		ret = read_data(media, req.media_len);
	if (ret)
		goto early;

	ret = engine_run(prompt, req.prompt_len, media, req.media_len, req.max_tokens, emit_text,
			 NULL, &done, err, sizeof(err));
	if (lost) {
		ret = -ECONNRESET;
	} else if (ret == -EPIPE) {
		fprintf(stderr, "g2g-llm-worker[%s]: the client went away\n", vm);
		done.status = -EPIPE;
		ret = end(&done);
	} else if (ret) {
		ret = fail(ret, "%s", err);
	} else {
		fprintf(stderr, "g2g-llm-worker[%s]: %zu bytes of media, %u prompt tokens in %u ms, "
			"%u generated in %u ms (%.1f tokens/s)\n", vm, (size_t)req.media_len,
			done.n_prompt, done.prompt_ms, done.n_gen, done.gen_ms,
			done.gen_ms ? done.n_gen * 1e3 / done.gen_ms : 0.0);
		ret = end(&done);
	}
out:
	free(prompt);
	free(media);
	return ret;
early:
	free(prompt);
	free(media);
	if (ret == -ECONNRESET)
		return ret;
	if (ret == -EPIPE) {
		done.status = -EPIPE;
		return end(&done);
	}
	return fail(ret, "malformed session");
}

/* --- main ------------------------------------------------------------------------- */

static int connect_listener(const char *path)
{
	struct sockaddr_un a = { .sun_family = AF_UNIX };
	size_t n = strlen(vm);

	if (strlen(path) >= sizeof(a.sun_path))
		return -1;
	strcpy(a.sun_path, path);
	for (int tries = 0;; tries++) {
		sock = socket(AF_UNIX, SOCK_SEQPACKET | SOCK_CLOEXEC, 0);
		if (sock < 0)
			return -1;
		if (!connect(sock, (struct sockaddr *)&a, sizeof(a)))
			break;
		if (!tries)
			fprintf(stderr, "g2g-llm-worker[%s]: waiting for the listener at %s\n", vm, path);
		close(sock);
		sleep(1);
	}
	if (wsend(W_HELLO, vm, n)) {
		close(sock);
		return -1;
	}
	fprintf(stderr, "g2g-llm-worker[%s]: connected, waiting for sessions\n", vm);
	return 0;
}

static int usage(void)
{
	fprintf(stderr, "usage: g2g-llm-worker -n vm -m model.gguf -j mmproj.gguf [-c ctx]\n"
			"                      [-g gpu-layers] [-f video-fps] [-s socket]\n");
	return 2;
}

int main(int argc, char **argv)
{
	struct engine_opts o = { .n_ctx = 8192, .n_gpu_layers = 99, .fps = 1.0f };
	const char *path = WIRE_SOCKET;
	int opt;

	while ((opt = getopt(argc, argv, "n:m:j:c:g:f:s:")) != -1) {
		switch (opt) {
		case 'n': vm = optarg; break;
		case 'm': o.model = optarg; break;
		case 'j': o.mmproj = optarg; break;
		case 'c': o.n_ctx = atoi(optarg); break;
		case 'g': o.n_gpu_layers = atoi(optarg); break;
		case 'f': o.fps = atof(optarg); break;
		case 's': path = optarg; break;
		default: return usage();
		}
	}
	if (!vm || !*vm || strlen(vm) > 63)
		return usage();
#ifndef G2G_LLM_FAKE
	if (!o.model || !o.mmproj || o.n_ctx < 512)
		return usage();
#endif
	setvbuf(stderr, NULL, _IOLBF, 0);
	if (engine_init(&o))
		return 1;
	for (;;) {
		if (connect_listener(path))
			return 1;
		for (;;) {
			int t = wrecv();

			if (t < 0)
				break;
			if (t == W_START && session() == -ECONNRESET)
				break;
			/* Anything else here belongs to a session that has ended. */
		}
		fprintf(stderr, "g2g-llm-worker[%s]: disconnected by the listener; reconnecting\n", vm);
		close(sock);
		sleep(1);	/* a rejected worker must not spin */
	}
}
