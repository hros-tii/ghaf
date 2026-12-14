// SPDX-FileCopyrightText: 2022-2026 TII (SSRC) and the Ghaf contributors
// SPDX-License-Identifier: Apache-2.0
//
// g2g-llm-worker: answers the requests of ONE client VM, with its own copy of
// the model on its own CUDA context. It runs up to -p of that VM's requests at
// once, each in its own slot of the one llama context (see engine.h). One worker per client VM, each a separate
// process under its own user, so no VM's prompts, media or answers share a
// process, an address space or a GPU context with another VM's.
//
//   g2g-llm-worker -n vm -m model.gguf -j mmproj.gguf [-p parallel] [-c ctx]
//                  [-g gpu-layers] [-f video-fps] [-s socket]
//
// -c is the context of each request: the KV cache holds parallel x ctx tokens.
//
// It never touches g2g: g2gd owns /dev/pkvm-g2g, and the router (g2g-llm-router)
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
static int n_slots = 1;
static int sock = -1;
static int lost;		/* the router is gone */

enum { FREE, READING, RUNNING };

/* A session, from its 'S' to its 'E'. */
static struct wslot {
	int state;
	struct llm_req req;
	uint64_t got, total;	/* bytes of request, prompt and media */
	char *prompt;
	uint8_t *media;
} slots[ENGINE_MAX_SLOTS];

/* --- the socket to the router ---------------------------------------------------- */

/* Sends a record for a slot, split if it is too long for one message. */
static int wsend(char type, int slot, const void *data, size_t len)
{
	uint8_t buf[WIRE_MAX];

	if (lost)
		return -ECONNRESET;
	do {
		size_t n = len < WIRE_MAX - 2 ? len : WIRE_MAX - 2;

		buf[0] = type;
		buf[1] = slot;
		memcpy(buf + 2, data, n);
		if (send(sock, buf, n + 2, MSG_NOSIGNAL) != (ssize_t)(n + 2)) {
			lost = 1;
			return -ECONNRESET;
		}
		data = (const char *)data + n;
		len -= n;
	} while (len);
	return 0;
}

static void end(int slot, const struct llm_done *done)
{
	wsend(REC_END, slot, done, sizeof(*done));
	free(slots[slot].prompt);
	free(slots[slot].media);
	memset(&slots[slot], 0, sizeof(slots[slot]));
}

static void fail(int slot, int status, const char *fmt, ...)
{
	struct llm_done done = { .status = status };
	char m[256];
	va_list ap;

	va_start(ap, fmt);
	vsnprintf(m, sizeof(m), fmt, ap);
	va_end(ap);
	fprintf(stderr, "g2g-llm-worker[%s/%d]: request: %s\n", vm, slot, m);
	wsend(REC_ERROR, slot, m, strlen(m));
	end(slot, &done);
}

/* --- what the engine produces ------------------------------------------------------ */

static int on_text(void *arg, int slot, const char *piece, size_t len)
{
	(void)arg;
	return wsend(REC_TEXT, slot, piece, len);
}

static void on_end(void *arg, int slot, int status, const struct llm_done *done, const char *err)
{
	(void)arg;
	if (status && status != -EPIPE) {
		fail(slot, status, "%s", err);
		return;
	}
	if (!status)
		fprintf(stderr, "g2g-llm-worker[%s/%d]: %zu bytes of media, %u prompt tokens in "
			"%u ms, %u generated in %u ms (%.1f tokens/s)\n", vm, slot,
			(size_t)slots[slot].req.media_len, done->n_prompt, done->prompt_ms,
			done->n_gen, done->gen_ms, done->gen_ms ? done->n_gen * 1e3 / done->gen_ms : 0.0);
	end(slot, done);
}

static const struct engine_out out = { on_text, on_end, NULL };

/* --- a session's request, as it arrives ------------------------------------------- */

/* The request header is complete: check it and make room for the rest. */
static int header(int slot)
{
	struct wslot *w = &slots[slot];
	struct llm_req *r = &w->req;

	if (memcmp(r->magic, LLM_MAGIC, 8)) {
		fail(slot, -EPROTO, "not a g2g-llm request");
		return -1;
	}
	if (!r->max_tokens || r->max_tokens > LLM_MAX_TOKENS) {
		fail(slot, -EINVAL, "max_tokens must be 1..%u", LLM_MAX_TOKENS);
		return -1;
	}
	if (!r->prompt_len || r->prompt_len > LLM_MAX_PROMPT) {
		fail(slot, -EINVAL, "the prompt must be 1..%u bytes", LLM_MAX_PROMPT);
		return -1;
	}
	if (r->media_len > LLM_MAX_MEDIA) {
		fail(slot, -EINVAL, "the media must be at most %u bytes", LLM_MAX_MEDIA);
		return -1;
	}
	w->prompt = malloc(r->prompt_len);
	w->media = r->media_len ? malloc(r->media_len) : NULL;
	if (!w->prompt || (r->media_len && !w->media)) {
		fail(slot, -ENOMEM, "out of memory");
		return -1;
	}
	w->total = sizeof(*r) + r->prompt_len + r->media_len;
	return 0;
}

/* The whole request is here: start it. */
static void start(int slot)
{
	struct wslot *w = &slots[slot];
	char err[256] = "";
	int ret = engine_start(slot, w->prompt, w->req.prompt_len, w->media, w->req.media_len,
			       w->req.max_tokens, err, sizeof(err));

	free(w->prompt);
	free(w->media);
	w->prompt = NULL;
	w->media = NULL;
	if (ret) {
		fail(slot, ret, "%s", err);
		return;
	}
	w->state = RUNNING;
}

static void data(int slot, const uint8_t *p, size_t n)
{
	struct wslot *w = &slots[slot];

	while (n && w->state == READING) {
		size_t k;

		if (w->got < sizeof(w->req)) {
			k = sizeof(w->req) - w->got < n ? sizeof(w->req) - w->got : n;
			memcpy((uint8_t *)&w->req + w->got, p, k);
			w->got += k;
			if (w->got == sizeof(w->req) && header(slot))
				return;	/* failed: the slot is free again */
		} else if (w->got < sizeof(w->req) + w->req.prompt_len) {
			uint64_t off = w->got - sizeof(w->req);

			k = w->req.prompt_len - off < n ? w->req.prompt_len - off : n;
			memcpy(w->prompt + off, p, k);
			w->got += k;
		} else {
			uint64_t off = w->got - sizeof(w->req) - w->req.prompt_len;

			k = w->req.media_len - off < n ? w->req.media_len - off : n;
			memcpy(w->media + off, p, k);
			w->got += k;
		}
		p += k;
		n -= k;
		if (w->got == w->total)
			start(slot);
	}
	/* Bytes after the whole request: the client sent too much; ignored. */
}

static void abort_slot(int slot)
{
	struct llm_done done = { 0 };

	if (slots[slot].state == RUNNING)
		engine_stop(slot, &done);
	fprintf(stderr, "g2g-llm-worker[%s/%d]: the client went away\n", vm, slot);
	done.status = -EPIPE;
	end(slot, &done);
}

/* One message from the router. */
static void handle(const uint8_t *m, size_t n)
{
	int slot = n >= 2 ? m[1] : -1;

	if (slot < 0 || slot >= n_slots)
		return;
	switch (m[0]) {
	case W_START:
		if (slots[slot].state != FREE) {
			/* Never sent by a sane router: drop what was there. */
			abort_slot(slot);
		}
		slots[slot].state = READING;
		break;
	case W_DATA:
		data(slot, m + 2, n - 2);
		break;
	case W_ABORT:
		if (slots[slot].state != FREE)
			abort_slot(slot);
		break;
	}
}

/* Reads what the router has sent; waits for it if nothing is running. */
static void pump(void)
{
	static uint8_t m[WIRE_MAX];
	struct pollfd p = { .fd = sock, .events = POLLIN };

	if (poll(&p, 1, engine_busy() ? 0 : -1) <= 0)
		return;
	for (;;) {
		ssize_t r = recv(sock, m, sizeof(m), MSG_DONTWAIT);

		if (r < 0 && (errno == EAGAIN || errno == EINTR))
			return;
		if (r <= 0) {
			lost = 1;
			return;
		}
		handle(m, r);
		if (lost)
			return;
	}
}

/* --- main ------------------------------------------------------------------------- */

static int connect_router(const char *path)
{
	struct sockaddr_un a = { .sun_family = AF_UNIX };
	uint8_t hello[2 + 64];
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
			fprintf(stderr, "g2g-llm-worker[%s]: waiting for the router at %s\n", vm, path);
		close(sock);
		sleep(1);
	}
	hello[0] = W_HELLO;
	hello[1] = n_slots;
	memcpy(hello + 2, vm, n);
	if (send(sock, hello, 2 + n, MSG_NOSIGNAL) != (ssize_t)(2 + n)) {
		close(sock);
		return -1;
	}
	lost = 0;
	fprintf(stderr, "g2g-llm-worker[%s]: connected, %d session(s) at once\n", vm, n_slots);
	return 0;
}

/* The router is gone: whatever was going on is over. */
static void reset(void)
{
	struct llm_done done;

	for (int i = 0; i < n_slots; i++) {
		if (slots[i].state == RUNNING)
			engine_stop(i, &done);
		free(slots[i].prompt);
		free(slots[i].media);
		memset(&slots[i], 0, sizeof(slots[i]));
	}
}

static int usage(void)
{
	fprintf(stderr, "usage: g2g-llm-worker -n vm -m model.gguf -j mmproj.gguf [-p parallel]\n"
			"                      [-c ctx] [-g gpu-layers] [-f video-fps] [-s socket]\n");
	return 2;
}

int main(int argc, char **argv)
{
	struct engine_opts o = { .n_ctx = 8192, .n_gpu_layers = 99, .n_slots = 1, .fps = 1.0f };
	const char *path = WIRE_SOCKET;
	int opt;

	while ((opt = getopt(argc, argv, "n:m:j:p:c:g:f:s:")) != -1) {
		switch (opt) {
		case 'n': vm = optarg; break;
		case 'm': o.model = optarg; break;
		case 'j': o.mmproj = optarg; break;
		case 'p': o.n_slots = atoi(optarg); break;
		case 'c': o.n_ctx = atoi(optarg); break;
		case 'g': o.n_gpu_layers = atoi(optarg); break;
		case 'f': o.fps = atof(optarg); break;
		case 's': path = optarg; break;
		default: return usage();
		}
	}
	if (!vm || !*vm || strlen(vm) > 63)
		return usage();
	if (o.n_slots < 1 || o.n_slots > ENGINE_MAX_SLOTS || ENGINE_MAX_SLOTS > WIRE_MAX_SLOTS)
		return usage();
#ifndef G2G_LLM_FAKE
	if (!o.model || !o.mmproj || o.n_ctx < 512)
		return usage();
#endif
	n_slots = o.n_slots;
	setvbuf(stderr, NULL, _IOLBF, 0);
	if (engine_init(&o))
		return 1;
	for (;;) {
		if (connect_router(path))
			return 1;
		while (!lost) {
			pump();
			if (!lost && engine_busy())
				engine_step(&out);
		}
		reset();
		fprintf(stderr, "g2g-llm-worker[%s]: disconnected by the router; reconnecting\n", vm);
		close(sock);
		sleep(1);	/* a rejected worker must not spin */
	}
}
