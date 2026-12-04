/* SPDX-FileCopyrightText: 2022-2026 TII (SSRC) and the Ghaf contributors */
/* SPDX-License-Identifier: Apache-2.0 */
/*
 * The model of one g2g-llm worker: llama.cpp (libllama for the text, libmtmd
 * for images and video) on this process's GPU context. Built with
 * G2G_LLM_FAKE it needs no model and echoes what it gets, for tests.
 */
#ifndef G2G_LLM_ENGINE_H
#define G2G_LLM_ENGINE_H

#include <stddef.h>
#include <stdint.h>

#include "proto.h"

struct engine_opts {
	const char *model, *mmproj;
	int n_ctx, n_gpu_layers;
	float fps;
};

/* Called for every piece of the answer; nonzero stops the generation. */
typedef int (*emit_fn)(void *arg, const char *piece, size_t len);

double now_ms(void);

int engine_init(const struct engine_opts *o);

/*
 * Answers one request from an empty context, so a request can neither see
 * nor steer an earlier one. Returns 0, -EPIPE if emit stopped it, or another
 * negative errno with a message in err.
 */
int engine_run(const char *prompt, size_t plen, const uint8_t *media, size_t mlen,
	       uint32_t max_tokens, emit_fn emit, void *arg, struct llm_done *done,
	       char *err, size_t errlen);

#endif /* G2G_LLM_ENGINE_H */
