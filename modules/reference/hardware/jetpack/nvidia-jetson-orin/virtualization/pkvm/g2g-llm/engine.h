/* SPDX-FileCopyrightText: 2022-2026 TII (SSRC) and the Ghaf contributors */
/* SPDX-License-Identifier: Apache-2.0 */
/*
 * The model of one g2g-llm worker: llama.cpp (libllama for the text, libmtmd
 * for images and video) on this process's GPU context. Built with
 * G2G_LLM_FAKE it needs no model and echoes what it gets, for tests.
 *
 * Several requests run at once, one per slot. Each slot is its own sequence
 * in the one llama context (seq_id = slot) with its own share of the KV cache
 * and its own sampler: the model's weights are loaded once, and every decode
 * step makes one token for every running slot. A slot starts from an empty
 * sequence, so a request can neither see nor steer another one.
 */
#ifndef G2G_LLM_ENGINE_H
#define G2G_LLM_ENGINE_H

#include <stddef.h>
#include <stdint.h>

#include "proto.h"

#define ENGINE_MAX_SLOTS 8

struct engine_opts {
	const char *model, *mmproj;
	int n_ctx;		/* per slot */
	int n_gpu_layers;
	int n_slots;		/* 1..ENGINE_MAX_SLOTS */
	float fps;
};

/* What a decode step produced for a slot. */
struct engine_out {
	/* A piece of the answer for each slot (len 0: none this step). */
	int (*text)(void *arg, int slot, const char *piece, size_t len);
	/* A slot has finished: status 0, or a negative errno with a message. */
	void (*end)(void *arg, int slot, int status, const struct llm_done *done,
		    const char *err);
	void *arg;
};

double now_ms(void);

int engine_init(const struct engine_opts *o);

/*
 * Starts a request in a free slot: reads the prompt and the media (this takes
 * a while, and the other slots wait). On error the slot stays free, and err
 * says why. The engine keeps no pointer to prompt or media.
 */
int engine_start(int slot, const char *prompt, size_t plen, const uint8_t *media,
		 size_t mlen, uint32_t max_tokens, char *err, size_t errlen);

/* Is any slot generating? */
int engine_busy(void);

/* One step: a token for every running slot. Finished slots call out->end. */
void engine_step(const struct engine_out *out);

/* Stops a running slot (its client is gone); its stats go to *done. */
void engine_stop(int slot, struct llm_done *done);

#endif /* G2G_LLM_ENGINE_H */
