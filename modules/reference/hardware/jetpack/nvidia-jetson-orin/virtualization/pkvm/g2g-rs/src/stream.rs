// SPDX-FileCopyrightText: 2022-2026 TII (SSRC) and the Ghaf contributors
// SPDX-License-Identifier: Apache-2.0

//! Local unix stream sockets carrying frames (a u32 little-endian length,
//! then that many bytes), used without ever blocking: between g2gd and apps,
//! and between g2gd and local services.

use std::ffi::CString;
use std::os::raw::c_int;

fn errno() -> i32 {
    std::io::Error::last_os_error()
        .raw_os_error()
        .unwrap_or(libc::EIO)
}

/// One end of a local stream, with its buffers.
pub struct Stream {
    pub fd: c_int,
    inbuf: Vec<u8>, // bytes received, not yet framed
    out: Vec<u8>,   // framed bytes to send
    out_off: usize,
    /// The other end closed, or the socket failed: nothing more comes in.
    pub eof: bool,
}

impl Stream {
    pub fn new(fd: c_int) -> Stream {
        Stream {
            fd,
            inbuf: Vec::new(),
            out: Vec::new(),
            out_off: 0,
            eof: false,
        }
    }

    /// Bytes waiting to be framed.
    pub fn buffered(&self) -> usize {
        self.inbuf.len()
    }

    /// Bytes waiting to go out.
    pub fn unsent(&self) -> usize {
        self.out.len() - self.out_off
    }

    /// Reads what is there, without waiting, while less than `cap` is
    /// buffered. True if anything happened.
    pub fn read_some(&mut self, scratch: &mut [u8], cap: usize) -> bool {
        if self.eof || self.inbuf.len() >= cap {
            return false;
        }
        // SAFETY: a plain recv into our buffer.
        let n = unsafe {
            libc::recv(
                self.fd,
                scratch.as_mut_ptr().cast(),
                scratch.len(),
                libc::MSG_DONTWAIT,
            )
        };
        if n > 0 {
            self.inbuf.extend_from_slice(&scratch[..n as usize]);
            true
        } else if n == 0 || errno() != libc::EAGAIN {
            self.eof = true;
            true
        } else {
            false
        }
    }

    /// The next complete frame, removed from the input. Err(()) if it claims
    /// more than `max` bytes: the stream is then unusable.
    #[allow(clippy::result_unit_err)]
    pub fn take_frame(&mut self, max: usize) -> Result<Option<Vec<u8>>, ()> {
        if self.inbuf.len() < 4 {
            return Ok(None);
        }
        let n = u32::from_le_bytes(self.inbuf[..4].try_into().unwrap()) as usize;
        if n > max {
            return Err(());
        }
        if self.inbuf.len() < 4 + n {
            return Ok(None);
        }
        let f = self.inbuf[4..4 + n].to_vec();
        self.inbuf.drain(..4 + n);
        Ok(Some(f))
    }

    /// Queues a frame.
    pub fn push_frame(&mut self, data: &[u8]) {
        self.out
            .extend_from_slice(&(data.len() as u32).to_le_bytes());
        self.out.extend_from_slice(data);
    }

    /// Sends what it can without waiting. True if anything went out. A
    /// failure drops what is unsent and marks the stream ended.
    pub fn flush(&mut self) -> bool {
        if self.out_off == self.out.len() {
            return false;
        }
        let rest = &self.out[self.out_off..];
        // SAFETY: a plain send of our buffer.
        let n = unsafe {
            libc::send(
                self.fd,
                rest.as_ptr().cast(),
                rest.len(),
                libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL,
            )
        };
        if n > 0 {
            self.out_off += n as usize;
            if self.out_off == self.out.len() {
                self.out.clear();
                self.out_off = 0;
            }
            return true;
        }
        if n < 0 && errno() != libc::EAGAIN {
            self.eof = true;
            self.out.clear();
            self.out_off = 0;
        }
        false
    }

    /// The poll() events this stream waits for.
    pub fn events(&self, cap: usize) -> i16 {
        let mut ev = 0;
        if !self.eof && self.inbuf.len() < cap {
            ev |= libc::POLLIN;
        }
        if self.unsent() > 0 {
            ev |= libc::POLLOUT;
        }
        ev
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        // SAFETY: our fd.
        unsafe { libc::close(self.fd) };
    }
}

fn sockaddr(path: &str) -> Result<libc::sockaddr_un, String> {
    let mut a: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    a.sun_family = libc::AF_UNIX as libc::sa_family_t;
    if path.is_empty() || path.len() >= a.sun_path.len() {
        return Err(format!("{path}: bad socket path"));
    }
    for (d, s) in a.sun_path.iter_mut().zip(path.bytes()) {
        *d = s as libc::c_char;
    }
    Ok(a)
}

/// A listening, non-blocking stream socket at `path` (replacing a stale one).
pub fn listen(path: &str, mode: libc::mode_t) -> Result<c_int, String> {
    let a = sockaddr(path)?;
    let cpath = CString::new(path).map_err(|_| "bad socket path")?;
    // SAFETY: plain socket calls on our own descriptor and address.
    unsafe {
        libc::unlink(cpath.as_ptr());
        let fd = libc::socket(
            libc::AF_UNIX,
            libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
            0,
        );
        if fd < 0
            || libc::bind(
                fd,
                (&a as *const libc::sockaddr_un).cast(),
                std::mem::size_of_val(&a) as u32,
            ) != 0
            || libc::chmod(cpath.as_ptr(), mode) != 0
            || libc::listen(fd, 16) != 0
        {
            return Err(format!("{path}: {}", std::io::Error::last_os_error()));
        }
        Ok(fd)
    }
}

/// The next waiting connection, and who is on the other end.
pub fn accept(lsock: c_int) -> Option<(c_int, libc::ucred)> {
    // SAFETY: accept on our listening socket; SO_PEERCRED fills a ucred.
    unsafe {
        let fd = libc::accept4(
            lsock,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            libc::SOCK_CLOEXEC,
        );
        if fd < 0 {
            return None;
        }
        let mut cred: libc::ucred = std::mem::zeroed();
        let mut cl = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        if libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut cl,
        ) != 0
        {
            cred.uid = u32::MAX; // unknown: matches no one
        }
        Some((fd, cred))
    }
}

/// Connects to a local stream socket. Local connects finish at once.
pub fn connect(path: &str) -> Result<c_int, i32> {
    let a = sockaddr(path).map_err(|_| -libc::EINVAL)?;
    // SAFETY: plain socket calls on our own descriptor and address.
    unsafe {
        let fd = libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0);
        if fd < 0 {
            return Err(-errno());
        }
        if libc::connect(
            fd,
            (&a as *const libc::sockaddr_un).cast(),
            std::mem::size_of_val(&a) as u32,
        ) != 0
        {
            let e = -errno();
            libc::close(fd);
            return Err(e);
        }
        Ok(fd)
    }
}

/// The uid of a user name, or a number given as is.
pub fn user_uid(user: &str) -> Result<u32, String> {
    if user.starts_with(|c: char| c.is_ascii_digit()) {
        return user.parse().map_err(|_| format!("bad uid {user}"));
    }
    let cu = CString::new(user).map_err(|_| "bad user name")?;
    // SAFETY: getpwnam with a valid C string; the result is read at once.
    let pw = unsafe { libc::getpwnam(cu.as_ptr()) };
    if pw.is_null() {
        return Err(format!("no user {user}"));
    }
    Ok(unsafe { (*pw).pw_uid })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_across_a_socketpair() {
        let mut fds = [0; 2];
        // SAFETY: a socketpair for the test.
        assert_eq!(
            unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, fds.as_mut_ptr()) },
            0
        );
        let (mut a, mut b) = (Stream::new(fds[0]), Stream::new(fds[1]));
        let big = vec![9u8; 300_000];
        a.push_frame(b"one");
        a.push_frame(b"");
        a.push_frame(&big);
        let mut scratch = vec![0u8; 4096];
        let mut got = Vec::new();
        while got.len() < 3 {
            a.flush();
            b.read_some(&mut scratch, usize::MAX);
            while let Some(f) = b.take_frame(1 << 20).unwrap() {
                got.push(f);
            }
        }
        assert_eq!(got, vec![b"one".to_vec(), vec![], big]);
        a.push_frame(&[0; 50]);
        while b.buffered() < 54 {
            a.flush();
            b.read_some(&mut scratch, usize::MAX);
        }
        assert!(b.take_frame(49).is_err());
        drop(a);
        while !b.eof {
            b.read_some(&mut scratch, usize::MAX);
        }
    }
}
