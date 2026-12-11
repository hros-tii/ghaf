/* SPDX-FileCopyrightText: 2022-2026 TII (SSRC) and the Ghaf contributors */
/* SPDX-License-Identifier: Apache-2.0 */
/*
 * g2g-llm: ask the LLM in the GPU VM over a libg2g channel. No HTTP: the only
 * thing an app VM can do is send one prompt, with at most one image or video,
 * and read the answer.
 *
 * One request per channel. The client sends:
 *   1. struct llm_req
 *   2. the prompt, req.prompt_len bytes, in one record
 *   3. the media file (image or video, any format ffmpeg/stb_image reads),
 *      req.media_len bytes, split over as many records as needed
 * The server answers with records that start with a type byte:
 *   'T' + text  a piece of the answer, as it is generated
 *   'X' + text  an error message
 *   'E' + struct llm_done   the end; the client then closes the channel
 * The server never closes first after 'E': the client would lose what it has
 * not read yet.
 */
#ifndef G2G_LLM_PROTO_H
#define G2G_LLM_PROTO_H

#include <stdint.h>

#define LLM_SERVER		"gui-vm"
#define LLM_PAGES		512		/* ~1 MiB records each way */
#define LLM_SERVICE		"llm"		/* the name g2gd offers it under */
#define LLM_MAGIC		"g2gLLM01"
#define LLM_MAX_PROMPT		(64u * 1024)
#define LLM_MAX_MEDIA		(128u << 20)
#define LLM_MAX_TOKENS		4096
#define LLM_DEFAULT_TOKENS	256

#define REC_TEXT	'T'
#define REC_ERROR	'X'
#define REC_END		'E'

struct llm_req {
	char magic[8];		/* LLM_MAGIC, not NUL-terminated */
	uint32_t max_tokens;	/* 1..LLM_MAX_TOKENS */
	uint32_t prompt_len;	/* 1..LLM_MAX_PROMPT */
	uint64_t media_len;	/* 0..LLM_MAX_MEDIA */
};

struct llm_done {
	int32_t status;		/* 0, or a negative errno */
	uint32_t n_prompt;	/* prompt tokens, media included */
	uint32_t n_gen;		/* generated tokens */
	uint32_t prompt_ms;	/* reading the prompt and media */
	uint32_t gen_ms;	/* generating the answer */
};

#endif /* G2G_LLM_PROTO_H */
