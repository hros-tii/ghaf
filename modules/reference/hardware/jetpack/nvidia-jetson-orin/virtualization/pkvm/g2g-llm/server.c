// SPDX-FileCopyrightText: 2022-2026 TII (SSRC) and the Ghaf contributors
// SPDX-License-Identifier: Apache-2.0
//
// g2g-llm-server: the LLM of the GPU VM for app VMs, over libg2g, with no HTTP.
// It keeps one vision-language model on the GPU (llama.cpp: libllama for the
// text, libmtmd for images and video) and answers one request per channel:
// a prompt with at most one image or video, answered token by token. Nothing
// else is reachable: no model management, no settings, no network port.
//
//   g2g-llm-server -m model.gguf -j mmproj.gguf [-c ctx] [-g gpu-layers]
//                  [-f video-fps] [-p peers]
//
// Media files come from another VM and are untrusted: they are decoded by
// stb_image or by an ffmpeg subprocess (video), so run this as an unprivileged,
// sandboxed service. Every request starts from an empty context, so one
// request cannot see or steer another.
#define _GNU_SOURCE
#include <errno.h>
#include <getopt.h>
#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

#include "g2g.h"
#include "proto.h"

#ifndef G2G_LLM_FAKE
#include "ggml-backend.h"
#include "llama.h"
#include "mtmd-helper.h"
#include "mtmd.h"
#endif

#define RECV_MS		30000	/* each record of a request */
#define SEND_MS		30000
#define DRAIN_MS	5000	/* after 'E', for the client to close */

struct opts {
	const char *model, *mmproj, *peers;
	int n_ctx, n_gpu_layers;
	float fps;
};

/* Called for every piece of the answer; nonzero stops the generation. */
typedef int (*emit_fn)(void *arg, const char *piece, size_t len);

static inline double now_ms(void)
{
	struct timespec t;

	clock_gettime(CLOCK_MONOTONIC, &t);
	return t.tv_sec * 1e3 + t.tv_nsec / 1e6;
}

/* --- the model --------------------------------------------------------------- */

#ifndef G2G_LLM_FAKE

static struct {
	struct llama_model *model;
	struct llama_context *lctx;
	const struct llama_vocab *vocab;
	struct llama_sampler *smpl;
	mtmd_context *mctx;
	const char *tmpl;
	struct mtmd_helper_init_opt media_opt;
	char *text;		/* the formatted chat */
	int text_cap;
} E;

static void log_cb(enum ggml_log_level level, const char *text, void *user)
{
	(void)user;
	if (level >= GGML_LOG_LEVEL_WARN || level == GGML_LOG_LEVEL_NONE)
		fputs(text, stderr);
}

static int engine_init(const struct opts *o)
{
	struct llama_model_params mp = llama_model_default_params();
	struct llama_context_params cp = llama_context_default_params();
	struct mtmd_context_params xp = mtmd_context_params_default();
	struct llama_sampler_chain_params sp = llama_sampler_chain_default_params();

	llama_log_set(log_cb, NULL);
	mtmd_helper_log_set(log_cb, NULL);
	llama_backend_init();
#ifdef G2G_GGML_BACKEND_DIR
	ggml_backend_load_all_from_path(G2G_GGML_BACKEND_DIR);
#else
	ggml_backend_load_all();
#endif
	for (size_t i = 0; i < ggml_backend_dev_count(); i++) {
		ggml_backend_dev_t d = ggml_backend_dev_get(i);

		fprintf(stderr, "g2g-llm: device %s: %s\n", ggml_backend_dev_name(d),
			ggml_backend_dev_description(d));
	}

	mp.n_gpu_layers = o->n_gpu_layers;
	E.model = llama_model_load_from_file(o->model, mp);
	if (!E.model) {
		fprintf(stderr, "g2g-llm: cannot load the model %s\n", o->model);
		return -1;
	}
	cp.n_ctx = o->n_ctx;
	E.lctx = llama_init_from_model(E.model, cp);
	if (!E.lctx) {
		fprintf(stderr, "g2g-llm: cannot create a context\n");
		return -1;
	}
	E.vocab = llama_model_get_vocab(E.model);
	E.tmpl = llama_model_chat_template(E.model, NULL);
	if (!E.tmpl) {
		fprintf(stderr, "g2g-llm: the model has no chat template\n");
		return -1;
	}

	xp.use_gpu = o->n_gpu_layers != 0;
	xp.print_timings = false;
	E.mctx = mtmd_init_from_file(o->mmproj, E.model, xp);
	if (!E.mctx) {
		fprintf(stderr, "g2g-llm: cannot load the media projector %s\n", o->mmproj);
		return -1;
	}
	E.media_opt = mtmd_helper_init_opt_default();
	E.media_opt.video_params.fps_target = o->fps;

	E.smpl = llama_sampler_chain_init(sp);
	llama_sampler_chain_add(E.smpl, llama_sampler_init_top_k(40));
	llama_sampler_chain_add(E.smpl, llama_sampler_init_top_p(0.95f, 1));
	llama_sampler_chain_add(E.smpl, llama_sampler_init_temp(0.7f));
	llama_sampler_chain_add(E.smpl, llama_sampler_init_dist(LLAMA_DEFAULT_SEED));

	fprintf(stderr, "g2g-llm: model ready: context %u tokens, images %s, video %s\n",
		llama_n_ctx(E.lctx), mtmd_support_vision(E.mctx) ? "yes" : "no",
		mtmd_helper_support_video(E.mctx) ? "yes" : "no");
	return 0;
}

/* The chat template, with the media marker in front of the prompt if needed. */
static int format_chat(const char *prompt, size_t plen, int with_media)
{
	const char *marker = mtmd_default_marker();
	size_t mlen = with_media ? strlen(marker) + 1 : 0;
	char *content = malloc(mlen + plen + 1);
	struct llama_chat_message msg = { "user", content };
	int n;

	if (!content)
		return -ENOMEM;
	if (with_media)
		sprintf(content, "%s\n", marker);
	memcpy(content + mlen, prompt, plen);
	content[mlen + plen] = 0;

	n = llama_chat_apply_template(E.tmpl, &msg, 1, true, E.text, E.text_cap);
	if (n >= E.text_cap) {
		char *t = realloc(E.text, n + 1);

		if (!t) {
			free(content);
			return -ENOMEM;
		}
		E.text = t;
		E.text_cap = n + 1;
		n = llama_chat_apply_template(E.tmpl, &msg, 1, true, E.text, E.text_cap);
	}
	free(content);
	return n < 0 ? -ENOTSUP : n;
}

static int engine_run(const char *prompt, size_t plen, const uint8_t *media, size_t mlen,
		      uint32_t max_tokens, emit_fn emit, void *arg, struct llm_done *done,
		      char *err, size_t errlen)
{
	struct mtmd_helper_bitmap_wrapper bm = { NULL, NULL };
	mtmd_input_chunks *chunks = NULL;
	const mtmd_bitmap *bitmaps[1];
	mtmd_input_text text;
	llama_pos n_past = 0;
	uint32_t n_ctx = llama_n_ctx(E.lctx);
	double t0 = now_ms(), t1;
	int n, ret = 0;

	llama_memory_clear(llama_get_memory(E.lctx), true);
	llama_sampler_reset(E.smpl);

	n = format_chat(prompt, plen, mlen > 0);
	if (n < 0) {
		snprintf(err, errlen, "cannot format the prompt with the model's chat template");
		return n;
	}
	if (mlen) {
		bm = mtmd_helper_bitmap_init_from_buf(E.mctx, media, mlen, false, E.media_opt);
		if (!bm.bitmap) {
			snprintf(err, errlen, "the media is not a readable image or video");
			return -EINVAL;
		}
		bitmaps[0] = bm.bitmap;
	}

	chunks = mtmd_input_chunks_init();
	text = (mtmd_input_text){ E.text, (size_t)n, true, true };
	n = mtmd_tokenize(E.mctx, chunks, &text, bitmaps, mlen ? 1 : 0);
	if (n) {
		snprintf(err, errlen, n == 1 ? "the prompt must not contain the media marker"
					     : "cannot preprocess the media");
		ret = -EINVAL;
		goto out;
	}
	done->n_prompt = mtmd_helper_get_n_tokens(chunks);
	if (done->n_prompt + max_tokens > n_ctx) {
		snprintf(err, errlen, "%u prompt tokens + %u to generate exceed the context (%u)",
			 done->n_prompt, max_tokens, n_ctx);
		ret = -E2BIG;
		goto out;
	}
	if (mtmd_helper_eval_chunks(E.mctx, E.lctx, chunks, 0, 0, llama_n_batch(E.lctx), true,
				    &n_past)) {
		snprintf(err, errlen, "cannot evaluate the prompt");
		ret = -EIO;
		goto out;
	}
	t1 = now_ms();
	done->prompt_ms = t1 - t0;

	while (done->n_gen < max_tokens) {
		llama_token tok = llama_sampler_sample(E.smpl, E.lctx, -1);
		char piece[256];
		int k;

		if (llama_vocab_is_eog(E.vocab, tok))
			break;
		k = llama_token_to_piece(E.vocab, tok, piece, sizeof(piece), 0, false);
		if (k > 0 && emit(arg, piece, k)) {
			ret = -EPIPE;	/* the client is gone */
			break;
		}
		done->n_gen++;
		if (llama_decode(E.lctx, llama_batch_get_one(&tok, 1))) {
			snprintf(err, errlen, "cannot decode token %u", done->n_gen);
			ret = -EIO;
			break;
		}
	}
	done->gen_ms = now_ms() - t1;
out:
	mtmd_input_chunks_free(chunks);
	if (bm.bitmap)
		mtmd_bitmap_free(bm.bitmap);
	if (bm.video_ctx)
		mtmd_helper_video_free(bm.video_ctx);
	return ret;
}

#else /* G2G_LLM_FAKE: for tests, answers with what it got */

static int engine_init(const struct opts *o)
{
	(void)o;
	return 0;
}

static int engine_run(const char *prompt, size_t plen, const uint8_t *media, size_t mlen,
		      uint32_t max_tokens, emit_fn emit, void *arg, struct llm_done *done,
		      char *err, size_t errlen)
{
	char line[128];
	uint32_t sum = 0;

	if (plen >= 5 && !memcmp(prompt, "error", 5)) {
		snprintf(err, errlen, "asked for an error");
		return -EINVAL;
	}
	for (size_t i = 0; i < mlen; i++)
		sum = sum * 31 + media[i];
	snprintf(line, sizeof(line), "media %zu bytes, sum %08x; prompt: ", mlen, sum);
	if (emit(arg, line, strlen(line)))
		return -EPIPE;
	for (size_t i = 0; i < plen && done->n_gen < max_tokens; i += 3, done->n_gen++)
		if (emit(arg, prompt + i, plen - i < 3 ? plen - i : 3))
			return -EPIPE;
	done->n_prompt = plen;
	return 0;
}

#endif

/* --- the channel --------------------------------------------------------------- */

static uint8_t *rec, *tx;

static int send_rec(struct g2g_chan *c, char type, const void *data, size_t len)
{
	size_t max = g2g_chan_max_record(c) - 1;

	do {
		size_t n = len < max ? len : max;

		tx[0] = type;
		memcpy(tx + 1, data, n);
		if (g2g_chan_send(c, tx, n + 1, SEND_MS))
			return -EPIPE;
		data = (const char *)data + n;
		len -= n;
	} while (len);
	return 0;
}

static int emit_text(void *arg, const char *piece, size_t len)
{
	return send_rec(arg, REC_TEXT, piece, len);
}

static int fail(struct g2g_chan *c, int status, const char *fmt, ...)
{
	struct llm_done done = { .status = status };
	char msg[256];
	va_list ap;

	va_start(ap, fmt);
	vsnprintf(msg, sizeof(msg), fmt, ap);
	va_end(ap);
	fprintf(stderr, "g2g-llm: request from %s: %s\n", g2g_chan_peer(c), msg);
	if (send_rec(c, REC_ERROR, msg, strlen(msg)) || send_rec(c, REC_END, &done, sizeof(done)))
		return -EPIPE;
	return 0;
}

/* Serves one request. Returns 0 if the client should close the channel. */
static int serve(struct g2g_chan *c)
{
	struct llm_req req;
	struct llm_done done = { 0 };
	char *prompt = NULL, err[256] = "";
	uint8_t *media = NULL;
	size_t got = 0;
	ssize_t r;
	int ret;

	r = g2g_chan_recv(c, rec, G2G_MAX_RECORD, RECV_MS);
	if (r != (ssize_t)sizeof(req) || memcmp(rec, LLM_MAGIC, 8)) {
		fprintf(stderr, "g2g-llm: request from %s: not a g2g-llm request\n",
			g2g_chan_peer(c));
		return -EPROTO;
	}
	memcpy(&req, rec, sizeof(req));
	if (!req.max_tokens || req.max_tokens > LLM_MAX_TOKENS)
		return fail(c, -EINVAL, "max_tokens must be 1..%u", LLM_MAX_TOKENS);
	if (!req.prompt_len || req.prompt_len > LLM_MAX_PROMPT)
		return fail(c, -EINVAL, "the prompt must be 1..%u bytes", LLM_MAX_PROMPT);
	if (req.media_len > LLM_MAX_MEDIA)
		return fail(c, -EINVAL, "the media must be at most %u bytes", LLM_MAX_MEDIA);

	prompt = malloc(req.prompt_len);
	media = req.media_len ? malloc(req.media_len) : NULL;
	if (!prompt || (req.media_len && !media)) {
		ret = fail(c, -ENOMEM, "out of memory");
		goto out;
	}
	r = g2g_chan_recv(c, prompt, req.prompt_len, RECV_MS);
	if (r != req.prompt_len) {
		ret = -EPROTO;
		goto out;
	}
	while (got < req.media_len) {
		r = g2g_chan_recv(c, media + got, req.media_len - got, RECV_MS);
		if (r <= 0) {
			ret = -EPROTO;
			goto out;
		}
		got += r;
	}

	ret = engine_run(prompt, req.prompt_len, media, req.media_len, req.max_tokens, emit_text,
			 c, &done, err, sizeof(err));
	if (ret == -EPIPE)
		goto out;
	if (ret) {
		ret = fail(c, ret, "%s", err);
		goto out;
	}
	fprintf(stderr, "g2g-llm: request from %s: %zu bytes of media, %u prompt tokens in %u ms, "
		"%u generated in %u ms (%.1f tokens/s)\n", g2g_chan_peer(c), (size_t)req.media_len,
		done.n_prompt, done.prompt_ms, done.n_gen, done.gen_ms,
		done.gen_ms ? done.n_gen * 1e3 / done.gen_ms : 0.0);
	ret = send_rec(c, REC_END, &done, sizeof(done));
out:
	free(prompt);
	free(media);
	return ret;
}

static int usage(void)
{
	fprintf(stderr, "usage: g2g-llm-server -m model.gguf -j mmproj.gguf [-c ctx] [-g gpu-layers]\n"
			"                      [-f video-fps] [-p peers]\n");
	return 2;
}

#ifdef G2G_LLM_TEST
int llm_server_main(int argc, char **argv)
#else
int main(int argc, char **argv)
#endif
{
	struct opts o = { .peers = G2G_PEERS_DEFAULT, .n_ctx = 8192, .n_gpu_layers = 99,
			  .fps = 1.0f };
	struct g2g *g;
	int opt, ret;

	while ((opt = getopt(argc, argv, "m:j:c:g:f:p:")) != -1) {
		switch (opt) {
		case 'm': o.model = optarg; break;
		case 'j': o.mmproj = optarg; break;
		case 'c': o.n_ctx = atoi(optarg); break;
		case 'g': o.n_gpu_layers = atoi(optarg); break;
		case 'f': o.fps = atof(optarg); break;
		case 'p': o.peers = optarg; break;
		default: return usage();
		}
	}
#ifndef G2G_LLM_FAKE
	if (!o.model || !o.mmproj || o.n_ctx < 512)
		return usage();
#endif
	rec = malloc(G2G_MAX_RECORD);
	tx = malloc(G2G_MAX_RECORD);
	if (!rec || !tx || engine_init(&o))
		return 1;
	ret = g2g_open(&g, o.peers);
	if (ret) {
		fprintf(stderr, "g2g_open: %s\n", strerror(-ret));
		return 1;
	}
	fprintf(stderr, "g2g-llm: waiting for requests\n");
	for (;;) {
		struct g2g_chan *c;

		ret = g2g_chan_listen(g, &c, -1);
		if (ret) {
			fprintf(stderr, "g2g-llm: listen: %s\n", strerror(-ret));
			sleep(1);
			continue;
		}
		if (!serve(c)) {
			/* Let the client read everything and close first. */
			while (g2g_chan_recv(c, rec, G2G_MAX_RECORD, DRAIN_MS) >= 0)
				;
		}
		g2g_chan_close(c);
	}
}
