/* SPDX-FileCopyrightText: 2022-2026 TII (SSRC) and the Ghaf contributors */
/* SPDX-License-Identifier: Apache-2.0 */
/*
 * Between the g2g-llm router and its workers, inside the GPU VM: a
 * SOCK_SEQPACKET unix socket, so every message keeps its boundaries. Each
 * message starts with a type byte.
 *
 * worker -> router
 *   'H' n + VM name    once, after connecting: the client VM this worker
 *                      serves, and n (1..8), how many sessions it runs at
 *                      once. The router checks the worker's uid
 *                      (SO_PEERCRED) against the user configured for that VM.
 *   'T' 'X' 'E' slot + ...   the answer records of proto.h for the session
 *                      in that slot, passed to its client as they are. 'E'
 *                      ends the session and frees the slot.
 *
 * router -> worker
 *   'S' slot           a new session starts in a free slot (0..n-1).
 *   'D' slot + bytes   bytes from the client, in order: struct llm_req, the
 *                      prompt, the media. Message boundaries mean nothing.
 *   'A' slot           the client is gone: stop, and still end with 'E'.
 *
 * Messages for a free slot are left over from an ended session: ignored.
 *
 * The worker never touches g2g, and the router never touches the model or
 * the GPU. The router is in Rust (g2g-rs/src/llm_router.rs), which keeps
 * its own copy of these constants: change both together.
 */
#ifndef G2G_LLM_WIRE_H
#define G2G_LLM_WIRE_H

#define WIRE_SOCKET	"/run/g2g-llm/workers.sock"
#define WIRE_MAX	(64u * 1024)	/* largest message, type and slot bytes included */
#define WIRE_MAX_SLOTS	8

#define W_HELLO		'H'
#define W_START		'S'
#define W_DATA		'D'
#define W_ABORT		'A'

#endif /* G2G_LLM_WIRE_H */
