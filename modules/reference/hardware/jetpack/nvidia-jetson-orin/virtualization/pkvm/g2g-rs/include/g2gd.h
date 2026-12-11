/* SPDX-FileCopyrightText: 2022-2026 TII (SSRC) and the Ghaf contributors */
/* SPDX-License-Identifier: Apache-2.0 */
/*
 * For apps: a service on another VM, through this VM's g2gd, with no library
 * and no access to /dev/pkvm-g2g. Header only.
 *
 * g2gd listens on a unix stream socket (G2GD_SOCKET). Frames are a u32
 * little-endian length and that many bytes:
 *   app -> g2gd, first:  u32 nr_pages (2..512) + peer + '\0' + service
 *   g2gd -> app, first:  i32 status (0 or -errno) + u32 max_record
 *   then both ways:      one frame per record, at most max_record bytes
 * Status -ENOENT: the peer offers no such service; -ECONNREFUSED: it is not
 * running there. Closing the socket ends the conversation; g2gd still
 * delivers what was sent before. When the peer closes, g2gd delivers what is
 * buffered and then closes the socket (read returns 0).
 *
 * Records from the peer are untrusted input, as with libg2g.
 */
#ifndef G2GD_H
#define G2GD_H

#include <errno.h>
#include <stdint.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/time.h>
#include <sys/un.h>
#include <unistd.h>

#define G2GD_SOCKET "/run/g2gd/apps.sock"

static inline int g2gd_io(int fd, void *buf, size_t len, int out)
{
	char *p = buf;

	while (len) {
		ssize_t n = out ? send(fd, p, len, MSG_NOSIGNAL) : read(fd, p, len);

		if (n < 0 && errno == EINTR)
			continue;
		if (n < 0)
			return errno == EAGAIN ? -ETIMEDOUT : -errno;
		if (n == 0)
			return -EPIPE;
		p += n;
		len -= n;
	}
	return 0;
}

/* Sends one record. */
static inline int g2gd_send(int fd, const void *buf, uint32_t len)
{
	unsigned char h[4] = { len, len >> 8, len >> 16, len >> 24 };
	int ret = g2gd_io(fd, h, 4, 1);

	return ret ? ret : g2gd_io(fd, (void *)buf, len, 1);
}

/*
 * Reads one record into buf: its length, -EPIPE once the channel is closed,
 * -EMSGSIZE if it does not fit (the channel is then unusable), -ETIMEDOUT.
 */
static inline ssize_t g2gd_recv(int fd, void *buf, size_t cap)
{
	unsigned char h[4];
	uint32_t len;
	int ret = g2gd_io(fd, h, 4, 0);

	if (ret)
		return ret;
	len = h[0] | h[1] << 8 | h[2] << 16 | (uint32_t)h[3] << 24;
	if (len > cap)
		return -EMSGSIZE;
	ret = g2gd_io(fd, buf, len, 0);
	return ret ? ret : (ssize_t)len;
}

/*
 * Opens a channel to `service` on `peer` through the g2gd at `path` (NULL: the
 * default).
 * Returns the socket, or a negative errno; *max_record gets the largest
 * record the channel carries. timeout_ms bounds every later read and write.
 */
static inline int g2gd_connect(const char *path, const char *peer, const char *service,
			       uint32_t nr_pages, int timeout_ms, uint32_t *max_record)
{
	struct sockaddr_un a = { .sun_family = AF_UNIX };
	struct timeval tv = { timeout_ms / 1000, (timeout_ms % 1000) * 1000 };
	unsigned char hello[4 + 64 + 32], rep[8];
	size_t n = strlen(peer), k = strlen(service);
	int fd, ret;

	if (!path)
		path = G2GD_SOCKET;
	if (strlen(path) >= sizeof(a.sun_path) || !n || n > 63 || !k || k > 31)
		return -EINVAL;
	strcpy(a.sun_path, path);
	fd = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
	if (fd < 0)
		return -errno;
	if (connect(fd, (struct sockaddr *)&a, sizeof(a))) {
		ret = -errno;
		close(fd);
		return ret;
	}
	setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof(tv));
	setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &tv, sizeof(tv));
	hello[0] = nr_pages;
	hello[1] = nr_pages >> 8;
	hello[2] = nr_pages >> 16;
	hello[3] = nr_pages >> 24;
	memcpy(hello + 4, peer, n);
	hello[4 + n] = 0;
	memcpy(hello + 5 + n, service, k);
	ret = g2gd_send(fd, hello, 5 + n + k);
	if (!ret) {
		ssize_t r = g2gd_recv(fd, rep, sizeof(rep));

		ret = r < 0 ? (int)r : r != 8 ? -EPROTO : 0;
	}
	if (!ret)
		ret = (int32_t)(rep[0] | rep[1] << 8 | rep[2] << 16 | (uint32_t)rep[3] << 24);
	if (ret) {
		close(fd);
		return ret;
	}
	*max_record = rep[4] | rep[5] << 8 | rep[6] << 16 | (uint32_t)rep[7] << 24;
	return fd;
}

#endif /* G2GD_H */
