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

#ifndef G2G_SEED
#define G2G_SEED LLAMA_DEFAULT_SEED	/* a random seed; tests fix one */
#endif
#endif

double now_ms(void)
{
	struct timespec t;

	clock_gettime(CLOCK_MONOTONIC, &t);
	return t.tv_sec * 1e3 + t.tv_nsec / 1e6;
}

#ifndef G2G_LLM_FAKE

struct slot {
	int on;
	struct llama_sampler *smpl;
	llama_pos n_past;
	llama_token next;	/* sampled, not yet given out */
	uint32_t max_tokens;
	struct llm_done done;
	double t_gen;
};

static struct {
	struct llama_model *model;
	struct llama_context *lctx;
	const struct llama_vocab *vocab;
	mtmd_context *mctx;
	const char *tmpl;
	struct mtmd_helper_init_opt media_opt;
	char *text;		/* the formatted chat */
	int text_cap;
	int n_slots;
	struct slot s[ENGINE_MAX_SLOTS];
	struct llama_batch batch;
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
	/* One sequence per slot, each with its own n_ctx of the KV cache. */
	E.n_slots = o->n_slots;
	cp.n_ctx = (uint32_t)o->n_ctx * o->n_slots;
	cp.n_seq_max = o->n_slots;
	cp.kv_unified = false;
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

	for (int i = 0; i < E.n_slots; i++) {
		struct llama_sampler *c = llama_sampler_chain_init(llama_sampler_chain_default_params());

		llama_sampler_chain_add(c, llama_sampler_init_top_k(40));
		llama_sampler_chain_add(c, llama_sampler_init_top_p(0.95f, 1));
		llama_sampler_chain_add(c, llama_sampler_init_temp(0.7f));
		llama_sampler_chain_add(c, llama_sampler_init_dist(G2G_SEED));
		E.s[i].smpl = c;
	}
	E.batch = llama_batch_init(E.n_slots, 0, 1);

	fprintf(stderr, "g2g-llm: model ready: %d slots of %u tokens, images %s, video %s\n",
		E.n_slots, llama_n_ctx_seq(E.lctx), mtmd_support_vision(E.mctx) ? "yes" : "no",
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

static void clear_seq(int slot)
{
	llama_memory_seq_rm(llama_get_memory(E.lctx), slot, -1, -1);
}

int engine_start(int slot, const char *prompt, size_t plen, const uint8_t *media, size_t mlen,
		 uint32_t max_tokens, char *err, size_t errlen)
{
	struct slot *s = &E.s[slot];
	struct mtmd_helper_bitmap_wrapper bm = { NULL, NULL };
	mtmd_input_chunks *chunks = NULL;
	const mtmd_bitmap *bitmaps[1];
	mtmd_input_text text;
	uint32_t n_ctx = llama_n_ctx_seq(E.lctx);
	double t0 = now_ms();
	int n, ret = 0;

	if (slot < 0 || slot >= E.n_slots || s->on) {
		snprintf(err, errlen, "slot %d is not free", slot);
		return -EBUSY;
	}
	memset(&s->done, 0, sizeof(s->done));
	s->max_tokens = max_tokens;
	s->n_past = 0;
	clear_seq(slot);
	llama_sampler_reset(s->smpl);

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
	s->done.n_prompt = mtmd_helper_get_n_tokens(chunks);
	if (s->done.n_prompt + max_tokens > n_ctx) {
		snprintf(err, errlen, "%u prompt tokens + %u to generate exceed the context (%u)",
			 s->done.n_prompt, max_tokens, n_ctx);
		ret = -E2BIG;
		goto out;
	}
	if (mtmd_helper_eval_chunks(E.mctx, E.lctx, chunks, 0, slot, llama_n_batch(E.lctx), true,
				    &s->n_past)) {
		snprintf(err, errlen, "cannot evaluate the prompt");
		clear_seq(slot);
		ret = -EIO;
		goto out;
	}
	/* The logits of the prompt's last token: the first token of the answer. */
	s->next = llama_sampler_sample(s->smpl, E.lctx, -1);
	s->t_gen = now_ms();
	s->done.prompt_ms = s->t_gen - t0;
	s->on = 1;
out:
	mtmd_input_chunks_free(chunks);
	if (bm.bitmap)
		mtmd_bitmap_free(bm.bitmap);
	if (bm.video_ctx)
		mtmd_helper_video_free(bm.video_ctx);
	return ret;
}

int engine_busy(void)
{
	for (int i = 0; i < E.n_slots; i++)
		if (E.s[i].on)
			return 1;
	return 0;
}

static void finish(const struct engine_out *out, int slot, int status, const char *err)
{
	struct slot *s = &E.s[slot];

	s->on = 0;
	s->done.status = status;
	s->done.gen_ms = now_ms() - s->t_gen;
	clear_seq(slot);
	out->end(out->arg, slot, status, &s->done, err);
}

void engine_step(const struct engine_out *out)
{
	int in_batch[ENGINE_MAX_SLOTS], n = 0;

	E.batch.n_tokens = 0;
	for (int i = 0; i < E.n_slots; i++) {
		struct slot *s = &E.s[i];
		char piece[256];
		int k;

		if (!s->on)
			continue;
		if (s->done.n_gen >= s->max_tokens || llama_vocab_is_eog(E.vocab, s->next)) {
			finish(out, i, 0, "");
			continue;
		}
		k = llama_token_to_piece(E.vocab, s->next, piece, sizeof(piece), 0, false);
		if (k > 0 && out->text(out->arg, i, piece, k)) {
			finish(out, i, -EPIPE, "");
			continue;
		}
		s->done.n_gen++;
		E.batch.token[n] = s->next;
		E.batch.pos[n] = s->n_past++;
		E.batch.n_seq_id[n] = 1;
		E.batch.seq_id[n][0] = i;
		E.batch.logits[n] = 1;
		in_batch[n++] = i;
	}
	if (!n)
		return;
	E.batch.n_tokens = n;
	if (llama_decode(E.lctx, E.batch)) {
		for (int j = 0; j < n; j++)
			finish(out, in_batch[j], -EIO, "cannot decode");
		return;
	}
	for (int j = 0; j < n; j++)
		E.s[in_batch[j]].next = llama_sampler_sample(E.s[in_batch[j]].smpl, E.lctx, j);
}

void engine_stop(int slot, struct llm_done *done)
{
	struct slot *s = &E.s[slot];

	if (!s->on)
		return;
	s->on = 0;
	s->done.gen_ms = now_ms() - s->t_gen;
	clear_seq(slot);
	*done = s->done;
}


#else /* G2G_LLM_FAKE: for tests, answers with what it got */

/*
 * Each slot answers "media N bytes, sum S; prompt: " and then the prompt, 3
 * bytes per step. "error..." fails at the start; "slow..." makes every step
 * take 20 ms, for all slots together, as a batched decode would.
 */
struct slot {
	int on, slow, header;
	char *prompt;
	size_t plen, off;
	uint32_t max_tokens, sum;
	size_t mlen;
	struct llm_done done;
};

static struct slot S[ENGINE_MAX_SLOTS];
static int n_slots;

int engine_init(const struct engine_opts *o)
{
	n_slots = o->n_slots;
	return 0;
}

int engine_start(int slot, const char *prompt, size_t plen, const uint8_t *media, size_t mlen,
		 uint32_t max_tokens, char *err, size_t errlen)
{
	struct slot *s = &S[slot];

	if (slot < 0 || slot >= n_slots || s->on) {
		snprintf(err, errlen, "slot %d is not free", slot);
		return -EBUSY;
	}
	if (plen >= 5 && !memcmp(prompt, "error", 5)) {
		snprintf(err, errlen, "asked for an error");
		return -EINVAL;
	}
	memset(s, 0, sizeof(*s));
	s->prompt = malloc(plen);
	if (!s->prompt) {
		snprintf(err, errlen, "out of memory");
		return -ENOMEM;
	}
	memcpy(s->prompt, prompt, plen);
	s->plen = plen;
	s->mlen = mlen;
	for (size_t i = 0; i < mlen; i++)
		s->sum = s->sum * 31 + media[i];
	s->slow = plen >= 4 && !memcmp(prompt, "slow", 4);
	s->max_tokens = max_tokens;
	s->done.n_prompt = plen;
	s->on = 1;
	return 0;
}

int engine_busy(void)
{
	for (int i = 0; i < n_slots; i++)
		if (S[i].on)
			return 1;
	return 0;
}

static void finish(const struct engine_out *out, int slot, int status)
{
	struct slot *s = &S[slot];

	s->on = 0;
	free(s->prompt);
	s->done.status = status;
	out->end(out->arg, slot, status, &s->done, "");
}

void engine_step(const struct engine_out *out)
{
	int slow = 0;

	for (int i = 0; i < n_slots; i++)
		slow |= S[i].on && S[i].slow;
	if (slow)
		usleep(20000);
	for (int i = 0; i < n_slots; i++) {
		struct slot *s = &S[i];
		char line[128];
		size_t k;

		if (!s->on)
			continue;
		if (!s->header) {
			s->header = 1;
			snprintf(line, sizeof(line), "media %zu bytes, sum %08x; prompt: ", s->mlen, s->sum);
			if (out->text(out->arg, i, line, strlen(line)))
				finish(out, i, -EPIPE);
			continue;
		}
		if (s->off >= s->plen || s->done.n_gen >= s->max_tokens) {
			finish(out, i, 0);
			continue;
		}
		k = s->plen - s->off < 3 ? s->plen - s->off : 3;
		if (out->text(out->arg, i, s->prompt + s->off, k)) {
			finish(out, i, -EPIPE);
			continue;
		}
		s->off += k;
		s->done.n_gen++;
	}
}

void engine_stop(int slot, struct llm_done *done)
{
	struct slot *s = &S[slot];

	if (!s->on)
		return;
	s->on = 0;
	free(s->prompt);
	*done = s->done;
}

#endif
