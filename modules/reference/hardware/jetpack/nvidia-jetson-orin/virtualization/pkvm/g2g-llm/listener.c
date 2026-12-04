// SPDX-FileCopyrightText: 2022-2026 TII (SSRC) and the Ghaf contributors
// SPDX-License-Identifier: Apache-2.0
//
// g2g-llm-listener: the g2g side of the GPU VM's LLM. It owns /dev/pkvm-g2g
// (the pKVM mailbox is one per VM, so only one process may), accepts g2g-llm
// channels from many client VMs at once, and hands each VM's sessions to that
// VM's own worker process (g2g-llm-worker) over a unix socket (wire.h).
//
//   g2g-llm-listener -w vm=user [-w vm=user ...] [-p peers] [-s socket]
//
// -w names the client VMs that may ask, and the user each VM's worker must run
// as: a worker is trusted for a VM only if the kernel says (SO_PEERCRED) that
// it runs as that VM's user. Workers run in parallel, one session at a time
// each; a VM's further sessions wait for its worker.
//
// The listener never touches the model or the GPU, and does not interpret
// what it passes on: requests are checked by the worker. It does see every
// session's bytes, so it is kept small.
#define _GNU_SOURCE
#include <ctype.h>
#include <errno.h>
#include <getopt.h>
#include <poll.h>
#include <pwd.h>
#include <signal.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <time.h>
#include <unistd.h>

#include "g2g.h"
#include "proto.h"
#include "wire.h"

#define MAX_WORKERS	16
#define MAX_SESSIONS	32
#define MAX_PER_VM	4	/* sessions one VM may have open or waiting */
#define MAX_CONNS	8	/* worker connections that have not said hello */
#define HELLO_MS	5000
#define WORKER_WAIT_MS	120000	/* a worker can take a while to load its model */
#define DRAIN_MS	5000	/* after 'E', for the client to close */
#define OUTQ		4

struct session;

struct worker {
	char vm[64];
	uid_t uid;
	int fd;			/* -1: not connected */
	struct session *cur;	/* the session it is serving */
};

enum state {
	QUEUED,		/* waiting for its VM's worker */
	ACTIVE,		/* the worker is serving it */
	ABORTED,	/* the client is gone; waiting for the worker's 'E' */
	CLOSING,	/* the worker is done; flushing, then waiting for the client to close */
};

struct rec {
	uint8_t *buf;
	size_t len;
};

struct session {
	unsigned long id;
	struct g2g_chan *c;
	struct worker *w;
	enum state state;
	double since;
	int start_pending, abort_pending, draining;
	uint8_t *in;		/* one client record, being passed to the worker */
	size_t in_len, in_off;
	struct rec outq[OUTQ];	/* records for the client */
	int nout;
};

static struct worker workers[MAX_WORKERS];
static int nworkers;
static struct session *sessions[MAX_SESSIONS];
static int nsess;
static struct {
	int fd;
	double since;
} conns[MAX_CONNS];
static int nconns;
static unsigned long next_id = 1;
static uint8_t wbuf[WIRE_MAX];

static double now_ms(void)
{
	struct timespec t;

	clock_gettime(CLOCK_MONOTONIC, &t);
	return t.tv_sec * 1e3 + t.tv_nsec / 1e6;
}

static void logf_(struct session *s, const char *fmt, ...)
{
	va_list ap;

	if (s)
		fprintf(stderr, "g2g-llm-listener: session %lu (%s): ", s->id, s->w ? s->w->vm :
			g2g_chan_peer(s->c));
	else
		fprintf(stderr, "g2g-llm-listener: ");
	va_start(ap, fmt);
	vfprintf(stderr, fmt, ap);
	va_end(ap);
	fputc('\n', stderr);
}

static struct worker *find_worker(const char *vm)
{
	for (int i = 0; i < nworkers; i++)
		if (!strcmp(workers[i].vm, vm))
			return &workers[i];
	return NULL;
}

/* --- records for the client ---------------------------------------------------- */

static void push_out(struct session *s, char type, const void *data, size_t len)
{
	uint8_t *b;

	if (s->nout == OUTQ || !(b = malloc(len + 1)))
		return;
	b[0] = type;
	memcpy(b + 1, data, len);
	s->outq[s->nout++] = (struct rec){ b, len + 1 };
}

static void clear_out(struct session *s)
{
	while (s->nout)
		free(s->outq[--s->nout].buf);
}

/* Sends what it can without waiting. -EPIPE: the client is gone. */
static int flush_out(struct session *s, int *progress)
{
	while (s->nout) {
		int r = g2g_chan_send(s->c, s->outq[0].buf, s->outq[0].len, 0);

		if (r == -ETIMEDOUT)
			return 0;
		if (r)
			return -EPIPE;
		free(s->outq[0].buf);
		memmove(s->outq, s->outq + 1, --s->nout * sizeof(s->outq[0]));
		*progress = 1;
	}
	return 0;
}

/* --- session life ---------------------------------------------------------------- */

static void to_closing(struct session *s)
{
	free(s->in);
	s->in = NULL;
	s->state = CLOSING;
	s->draining = 0;
}

static void fail(struct session *s, int status, const char *fmt, ...)
{
	struct llm_done done = { .status = status };
	char m[256];
	va_list ap;

	va_start(ap, fmt);
	vsnprintf(m, sizeof(m), fmt, ap);
	va_end(ap);
	logf_(s, "%s", m);
	clear_out(s);
	push_out(s, REC_ERROR, m, strlen(m));
	push_out(s, REC_END, &done, sizeof(done));
	to_closing(s);
}

static void finish(struct session *s)
{
	int i;

	if (s->w && s->w->cur == s)
		s->w->cur = NULL;
	clear_out(s);
	free(s->in);
	g2g_chan_close(s->c);
	for (i = 0; i < nsess && sessions[i] != s; i++)
		;
	memmove(sessions + i, sessions + i + 1, (--nsess - i) * sizeof(sessions[0]));
	free(s);
}

/* A one-byte message to a worker. 0, -EAGAIN, or another error. */
static int ctl(struct worker *w, char type)
{
	if (send(w->fd, &type, 1, MSG_DONTWAIT | MSG_NOSIGNAL) == 1)
		return 0;
	return errno == EAGAIN || errno == EWOULDBLOCK ? -EAGAIN : -errno;
}

static void worker_down(struct worker *w, const char *why)
{
	struct session *s = w->cur;

	logf_(NULL, "worker for %s: %s; it will have to reconnect", w->vm, why);
	close(w->fd);
	w->fd = -1;
	w->cur = NULL;
	if (!s)
		return;
	if (s->state == ACTIVE)
		fail(s, -EIO, "the worker for %s failed", w->vm);
	else
		to_closing(s);	/* aborted: the client is gone anyway */
}

static void client_gone(struct session *s)
{
	logf_(s, "the client went away");
	clear_out(s);
	if (s->state == ACTIVE) {
		s->state = ABORTED;
		s->abort_pending = 1;
	} else {
		to_closing(s);
	}
}

static void new_session(struct g2g_chan *c)
{
	struct session *s = calloc(1, sizeof(*s));
	int n = 0;

	if (!s) {
		g2g_chan_close(c);
		return;
	}
	s->id = next_id++;
	s->c = c;
	s->since = now_ms();
	s->state = QUEUED;
	sessions[nsess++] = s;
	s->w = find_worker(g2g_chan_peer(c));
	if (!s->w) {
		fail(s, -EACCES, "%s has no worker on this VM", g2g_chan_peer(c));
		return;
	}
	for (int i = 0; i < nsess; i++)
		n += sessions[i]->w == s->w && sessions[i]->state != CLOSING;
	if (n > MAX_PER_VM) {
		fail(s, -EBUSY, "too many requests from %s", s->w->vm);
		return;
	}
	logf_(s, "new");
}

/* One step of a session, without waiting. Returns nonzero if anything moved. */
static int step(struct session *s)
{
	struct worker *w = s->w;
	int progress = 0, r;

	switch (s->state) {
	case QUEUED:
		if (w->fd >= 0 && !w->cur) {
			s->in = malloc(G2G_MAX_RECORD);
			if (!s->in) {
				fail(s, -ENOMEM, "out of memory");
				return 1;
			}
			s->in_len = s->in_off = 0;
			w->cur = s;
			s->state = ACTIVE;
			s->start_pending = 1;
			progress = 1;
		} else if (now_ms() - s->since > WORKER_WAIT_MS) {
			fail(s, -EAGAIN, "no worker for %s is available", w->vm);
			return 1;
		} else {
			return 0;
		}
		/* fall through */
	case ACTIVE:
		if (s->start_pending) {
			r = ctl(w, W_START);
			if (r == -EAGAIN)
				return progress;
			if (r) {
				worker_down(w, strerror(-r));
				return 1;
			}
			s->start_pending = 0;
			progress = 1;
		}
		/* client -> worker */
		if (s->in_off == s->in_len) {
			ssize_t n = g2g_chan_recv(s->c, s->in, G2G_MAX_RECORD, 0);

			if (n > 0) {
				s->in_len = n;
				s->in_off = 0;
				progress = 1;
			} else if (n != -ETIMEDOUT) {
				client_gone(s);
				return 1;
			}
		}
		while (s->in_off < s->in_len) {
			size_t k = s->in_len - s->in_off;

			if (k > WIRE_MAX - 1)
				k = WIRE_MAX - 1;
			wbuf[0] = W_DATA;
			memcpy(wbuf + 1, s->in + s->in_off, k);
			if (send(w->fd, wbuf, k + 1, MSG_DONTWAIT | MSG_NOSIGNAL) != (ssize_t)(k + 1)) {
				if (errno == EAGAIN || errno == EWOULDBLOCK)
					break;
				worker_down(w, strerror(errno));
				return 1;
			}
			s->in_off += k;
			progress = 1;
		}
		/* worker -> client: what handle_worker() queued */
		if (flush_out(s, &progress))
			client_gone(s);
		return progress;

	case ABORTED:
		if (s->abort_pending) {
			r = ctl(w, W_ABORT);
			if (r == -EAGAIN)
				return 0;
			if (r) {
				worker_down(w, strerror(-r));
				return 1;
			}
			s->abort_pending = 0;
			return 1;
		}
		return 0;

	case CLOSING:
		if (flush_out(s, &progress)) {
			finish(s);
			return 1;
		}
		if (s->nout)
			return progress;
		if (!s->draining) {
			/* Let the client read everything and close first. */
			s->draining = 1;
			s->since = now_ms();
		}
		r = g2g_chan_recv(s->c, wbuf, sizeof(wbuf), 0);
		if ((r < 0 && r != -ETIMEDOUT && r != -EMSGSIZE) || now_ms() - s->since > DRAIN_MS) {
			finish(s);
			return 1;
		}
		return progress;
	}
	return progress;
}

/* --- workers ------------------------------------------------------------------- */

static void handle_worker(struct worker *w)
{
	struct session *s = w->cur;
	ssize_t r = recv(w->fd, wbuf, sizeof(wbuf), MSG_DONTWAIT);

	if (r < 0 && (errno == EAGAIN || errno == EWOULDBLOCK))
		return;
	if (r <= 0) {
		worker_down(w, r ? strerror(errno) : "disconnected");
		return;
	}
	if (!s) {
		worker_down(w, "sent a record outside a session");
		return;
	}
	if (wbuf[0] != REC_TEXT && wbuf[0] != REC_ERROR && wbuf[0] != REC_END) {
		worker_down(w, "sent a record of an unknown type");
		return;
	}
	if (s->state == ACTIVE)
		push_out(s, wbuf[0], wbuf + 1, r - 1);
	if (wbuf[0] == REC_END) {
		w->cur = NULL;
		to_closing(s);
	}
}

static void handle_hello(int i)
{
	int fd = conns[i].fd;
	struct ucred cred;
	socklen_t cl = sizeof(cred);
	struct worker *w;
	char name[64];
	ssize_t r = recv(fd, wbuf, sizeof(wbuf), MSG_DONTWAIT);

	if (r < 0 && (errno == EAGAIN || errno == EWOULDBLOCK))
		return;
	conns[i] = conns[--nconns];
	if (r < 2 || wbuf[0] != W_HELLO || r - 1 >= (ssize_t)sizeof(name)) {
		logf_(NULL, "a worker connection without a hello: dropped");
		close(fd);
		return;
	}
	memcpy(name, wbuf + 1, r - 1);
	name[r - 1] = 0;
	w = find_worker(name);
	if (getsockopt(fd, SOL_SOCKET, SO_PEERCRED, &cred, &cl) || !w || cred.uid != w->uid) {
		logf_(NULL, "rejected a worker for \"%s\" running as uid %ld: %s", name,
		      (long)cred.uid, !w ? "not a configured VM" : "not that VM's worker user");
		close(fd);
		return;
	}
	if (w->fd >= 0) {
		logf_(NULL, "rejected a second worker for %s", name);
		close(fd);
		return;
	}
	w->fd = fd;
	logf_(NULL, "worker for %s connected (pid %ld)", name, (long)cred.pid);
}

/* --- main ---------------------------------------------------------------------- */

static int add_worker(const char *arg)
{
	const char *eq = strchr(arg, '=');
	struct worker *w = &workers[nworkers];
	struct passwd *pw;

	if (!eq || eq == arg || eq - arg >= (long)sizeof(w->vm) || nworkers == MAX_WORKERS)
		return -1;
	memcpy(w->vm, arg, eq - arg);
	w->vm[eq - arg] = 0;
	if (find_worker(w->vm))
		return -1;
	if (isdigit((unsigned char)eq[1])) {
		w->uid = strtoul(eq + 1, NULL, 10);
	} else if ((pw = getpwnam(eq + 1))) {
		w->uid = pw->pw_uid;
	} else {
		fprintf(stderr, "g2g-llm-listener: no user %s\n", eq + 1);
		return -1;
	}
	w->fd = -1;
	nworkers++;
	return 0;
}

static int open_socket(const char *path)
{
	struct sockaddr_un a = { .sun_family = AF_UNIX };
	int fd;

	if (strlen(path) >= sizeof(a.sun_path))
		return -1;
	strcpy(a.sun_path, path);
	unlink(path);
	fd = socket(AF_UNIX, SOCK_SEQPACKET | SOCK_CLOEXEC, 0);
	if (fd < 0 || bind(fd, (struct sockaddr *)&a, sizeof(a)) || chmod(path, 0660) ||
	    listen(fd, MAX_CONNS)) {
		perror(path);
		return -1;
	}
	return fd;
}

static int usage(void)
{
	fprintf(stderr, "usage: g2g-llm-listener -w vm=user [-w vm=user ...] [-p peers] [-s socket]\n");
	return 2;
}

#ifdef G2G_LLM_TEST
int llm_listener_main(int argc, char **argv)
#else
int main(int argc, char **argv)
#endif
{
	const char *peers = G2G_PEERS_DEFAULT, *path = WIRE_SOCKET;
	struct pollfd pfd[1 + MAX_CONNS + MAX_WORKERS];
	struct worker *pw[MAX_WORKERS];
	struct g2g *g;
	int opt, lsock, ret;

	optind = 1;
	while ((opt = getopt(argc, argv, "w:p:s:")) != -1) {
		switch (opt) {
		case 'w':
			if (add_worker(optarg))
				return usage();
			break;
		case 'p': peers = optarg; break;
		case 's': path = optarg; break;
		default: return usage();
		}
	}
	if (!nworkers)
		return usage();
	setvbuf(stderr, NULL, _IOLBF, 0);
	signal(SIGPIPE, SIG_IGN);
	lsock = open_socket(path);
	if (lsock < 0)
		return 1;
	ret = g2g_open(&g, peers);
	if (ret) {
		fprintf(stderr, "g2g_open: %s\n", strerror(-ret));
		return 1;
	}
	logf_(NULL, "waiting for requests from %d VM(s); workers connect at %s", nworkers, path);

	for (;;) {
		int progress = 0, n = 0, nw = 0;
		struct g2g_chan *c;

		while (nsess < MAX_SESSIONS && !g2g_chan_listen(g, &c, 0)) {
			new_session(c);
			progress = 1;
		}
		for (int i = 0; i < nsess; i++) {
			struct session *s = sessions[i];

			progress |= step(s);
			if (i < nsess && sessions[i] != s)
				i--;	/* it finished and left the array */
		}

		pfd[n++] = (struct pollfd){ .fd = lsock, .events = POLLIN };
		for (int i = 0; i < nconns; i++)
			pfd[n++] = (struct pollfd){ .fd = conns[i].fd, .events = POLLIN };
		for (int i = 0; i < nworkers; i++) {
			struct worker *w = &workers[i];

			if (w->fd < 0)
				continue;
			/* Read the next record only when the last one has gone to the client. */
			pfd[n] = (struct pollfd){ .fd = w->fd };
			if (!w->cur || w->cur->state != ACTIVE || !w->cur->nout)
				pfd[n].events = POLLIN;
			pw[nw++] = w;
			n++;
		}
		if (poll(pfd, n, progress ? 0 : 1) <= 0)
			continue;

		for (int i = 0, k = 1 + nconns; i < nw; i++, k++)
			if (pfd[k].revents)
				handle_worker(pw[i]);
		for (int i = nconns - 1; i >= 0; i--)
			if (pfd[1 + i].revents)
				handle_hello(i);
			else if (now_ms() - conns[i].since > HELLO_MS) {
				close(conns[i].fd);
				conns[i] = conns[--nconns];
			}
		if (pfd[0].revents & POLLIN) {
			int fd = accept4(lsock, NULL, NULL, SOCK_CLOEXEC);

			if (fd >= 0 && nconns < MAX_CONNS) {
				conns[nconns].fd = fd;
				conns[nconns].since = now_ms();
				nconns++;
			} else if (fd >= 0) {
				close(fd);
			}
		}
	}
}
