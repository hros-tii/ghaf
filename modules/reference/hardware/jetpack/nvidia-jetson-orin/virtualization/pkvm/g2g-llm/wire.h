/* SPDX-FileCopyrightText: 2022-2026 TII (SSRC) and the Ghaf contributors */
/* SPDX-License-Identifier: Apache-2.0 */
/*
 * Between the g2g-llm listener and its workers, inside the GPU VM: a
 * SOCK_SEQPACKET unix socket, so every message keeps its boundaries. Each
 * message starts with a type byte.
 *
 * worker -> listener
 *   'H' + VM name    once, after connecting: the client VM this worker serves.
 *                    The listener checks the worker's uid (SO_PEERCRED)
 *                    against the user configured for that VM.
 *   'T' 'X' 'E' ...  during a session: the answer records of proto.h, passed
 *                    to the client as they are. 'E' ends the session.
 *
 * listener -> worker
 *   'S'              a new session starts.
 *   'D' + bytes      bytes from the client, in order: struct llm_req, the
 *                    prompt, the media. Message boundaries mean nothing.
 *   'A'              the client is gone: stop, and still end with 'E'.
 *
 * The worker never touches g2g, and the listener never touches the model or
 * the GPU. The listener is in Rust (g2g-rs/src/llm_listener.rs), which keeps
 * its own copy of these constants: change both together.
 */
#ifndef G2G_LLM_WIRE_H
#define G2G_LLM_WIRE_H

#define WIRE_SOCKET	"/run/g2g-llm/workers.sock"
#define WIRE_MAX	(64u * 1024)	/* largest message, type byte included */

#define W_HELLO		'H'
#define W_START		'S'
#define W_DATA		'D'
#define W_ABORT		'A'

#endif /* G2G_LLM_WIRE_H */
