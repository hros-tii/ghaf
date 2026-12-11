// SPDX-FileCopyrightText: 2022-2026 TII (SSRC) and the Ghaf contributors
// SPDX-License-Identifier: Apache-2.0
//
// The model of one g2g-llm worker. See engine.h.
#define _GNU_SOURCE
#include <errno.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

#include "engine.h"

#ifndef G2G_LLM_FAKE
#include "ggml-backend.h"
#include "llama.h"
#include "mtmd-helper.h"
#include "mtmd.h"
#endif

double now_ms(void)
{
	struct timespec t;

	clock_gettime(CLOCK_MONOTONIC, &t);
	return t.tv_sec * 1e3 + t.tv_nsec / 1e6;
}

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

int engine_init(const struct engine_opts *o)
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

int engine_run(const char *prompt, size_t plen, const uint8_t *media, size_t mlen,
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

int engine_init(const struct engine_opts *o)
{
	(void)o;
	return 0;
}

/* "error..." fails; "slow..." takes 20 ms per piece, to see workers overlap. */
int engine_run(const char *prompt, size_t plen, const uint8_t *media, size_t mlen,
	       uint32_t max_tokens, emit_fn emit, void *arg, struct llm_done *done,
	       char *err, size_t errlen)
{
	int slow = plen >= 4 && !memcmp(prompt, "slow", 4);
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
	for (size_t i = 0; i < plen && done->n_gen < max_tokens; i += 3, done->n_gen++) {
		if (slow)
			usleep(20000);
		if (emit(arg, prompt + i, plen - i < 3 ? plen - i : 3))
			return -EPIPE;
	}
	done->n_prompt = plen;
	return 0;
}

#endif
