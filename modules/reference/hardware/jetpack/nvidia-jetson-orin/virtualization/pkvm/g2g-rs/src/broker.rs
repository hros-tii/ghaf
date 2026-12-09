// SPDX-FileCopyrightText: 2022-2026 TII (SSRC) and the Ghaf contributors
// SPDX-License-Identifier: Apache-2.0

//! g2g-broker: the one process in a VM that owns /dev/pkvm-g2g (the pKVM
//! mailbox is one per VM), so that any number of local apps can use g2g at
//! once without linking libg2g or being allowed near the device.
//!
//! ```text
//! g2g-broker [-p peers] [-s socket]
//! ```
//!
//! Apps connect to a unix stream socket (default /run/g2g-broker/broker.sock;
//! who may connect is up to its permissions) and speak frames: a u32
//! little-endian length, then that many bytes.
//!
//! ```text
//! app -> broker  first frame:  u32 nr_pages (2..512) + the peer's name
//! broker -> app  first frame:  i32 status (0 or a negative errno) + u32 max_record
//! then both ways: one frame per g2g record, at most max_record bytes
//! ```
//!
//! The app closes the socket to close the channel. When the peer closes the
//! channel, the broker sends the app what is still buffered and then closes
//! the socket. The broker does not look inside records: it only knows peers
//! (from the g2g whitelist), not services.

#[cfg(feature = "mock")]
use std::ffi::CStr;
use std::ffi::CString;
use std::os::raw::c_int;
use std::time::{Duration, Instant};

use crate::{strerror, ChanId, G2g, MAX_RECORD};

pub const SOCKET: &str = "/run/g2g-broker/broker.sock";
const MAX_APPS: usize = 64;
const CONNECT: Duration = Duration::from_secs(10);
const OUT_HIGH: usize = 256 * 1024; // stop reading the channel above this much unsent to the app
const READ_CHUNK: usize = 64 * 1024;

#[derive(PartialEq, Eq, Debug)]
enum State {
    Hello,
    Connecting,
    Open,
    Closing, // flush what is left to the app, then close
}

struct App {
    fd: c_int,
    uid: u32,
    pid: i32,
    state: State,
    chan: Option<ChanId>,
    peer: String,
    since: Instant,
    max_record: usize,
    inbuf: Vec<u8>,           // bytes from the app, not yet framed
    pending: Option<Vec<u8>>, // a record for the channel, waiting for room
    out: Vec<u8>,             // framed bytes for the app
    out_off: usize,
    app_eof: bool,
    chan_gone: bool,
    done: bool,
}

fn errno() -> i32 {
    std::io::Error::last_os_error()
        .raw_os_error()
        .unwrap_or(libc::EIO)
}

fn frame(out: &mut Vec<u8>, data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(data);
}

/// The next complete frame in buf, removed from it. Err if it claims more than `max`.
fn take_frame(buf: &mut Vec<u8>, max: usize) -> Result<Option<Vec<u8>>, ()> {
    if buf.len() < 4 {
        return Ok(None);
    }
    let n = u32::from_le_bytes(buf[..4].try_into().unwrap()) as usize;
    if n > max {
        return Err(());
    }
    if buf.len() < 4 + n {
        return Ok(None);
    }
    let rec = buf[4..4 + n].to_vec();
    buf.drain(..4 + n);
    Ok(Some(rec))
}

struct Broker {
    g: G2g,
    apps: Vec<App>,
    rbuf: Vec<u8>,
}

impl Broker {
    fn log(a: &App, msg: &str) {
        let peer = if a.peer.is_empty() {
            "-"
        } else {
            a.peer.as_str()
        };
        eprintln!(
            "g2g-broker: app pid {} uid {} -> {peer}: {msg}",
            a.pid, a.uid
        );
    }

    fn reply(a: &mut App, status: i32, max_record: u32) {
        let mut r = [0u8; 8];
        r[..4].copy_from_slice(&status.to_le_bytes());
        r[4..].copy_from_slice(&max_record.to_le_bytes());
        frame(&mut a.out, &r);
    }

    fn refuse(a: &mut App, status: i32, why: &str) {
        Self::log(a, &format!("refused: {why}"));
        Self::reply(a, status, 0);
        a.state = State::Closing;
    }

    /// Reads what the app has sent, without waiting.
    fn read_app(&mut self, i: usize) -> bool {
        let a = &mut self.apps[i];
        if a.app_eof || a.inbuf.len() >= MAX_RECORD + 4 {
            return false;
        }
        // SAFETY: a plain recv into our buffer.
        let n = unsafe {
            libc::recv(
                a.fd,
                self.rbuf.as_mut_ptr().cast(),
                self.rbuf.len(),
                libc::MSG_DONTWAIT,
            )
        };
        if n > 0 {
            a.inbuf.extend_from_slice(&self.rbuf[..n as usize]);
            true
        } else if n == 0 || errno() != libc::EAGAIN {
            a.app_eof = true;
            true
        } else {
            false
        }
    }

    /// Writes what it can to the app, without waiting.
    fn write_app(a: &mut App) -> bool {
        if a.out_off == a.out.len() {
            return false;
        }
        let rest = &a.out[a.out_off..];
        // SAFETY: a plain send of our buffer.
        let n = unsafe {
            libc::send(
                a.fd,
                rest.as_ptr().cast(),
                rest.len(),
                libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL,
            )
        };
        if n > 0 {
            a.out_off += n as usize;
            if a.out_off == a.out.len() {
                a.out.clear();
                a.out_off = 0;
            }
            true
        } else {
            if n < 0 && errno() != libc::EAGAIN {
                a.app_eof = true; // the app is gone: nothing more to deliver
                a.out.clear();
                a.out_off = 0;
            }
            false
        }
    }

    fn close_chan(&mut self, i: usize) {
        if let Some(c) = self.apps[i].chan.take() {
            self.g.close(c);
        }
    }

    /// One step for one app, without waiting. True if anything moved.
    fn step(&mut self, i: usize) -> bool {
        let mut progress = self.read_app(i);
        match self.apps[i].state {
            State::Hello => {
                let a = &mut self.apps[i];
                match take_frame(&mut a.inbuf, 4 + 63) {
                    Err(()) => Self::refuse(a, -libc::EPROTO, "bad first frame"),
                    Ok(None) if a.app_eof => a.done = true,
                    Ok(None) => {}
                    Ok(Some(h)) => {
                        progress = true;
                        let name = std::str::from_utf8(h.get(4..).unwrap_or(&[])).unwrap_or("");
                        if h.len() < 5 || name.is_empty() {
                            Self::refuse(a, -libc::EINVAL, "bad first frame");
                        } else {
                            let pages = u32::from_le_bytes(h[..4].try_into().unwrap());
                            a.peer = name.to_owned();
                            match self.g.connect_begin(name, pages) {
                                Ok(c) => {
                                    let a = &mut self.apps[i];
                                    a.chan = Some(c);
                                    a.state = State::Connecting;
                                    a.since = Instant::now();
                                }
                                Err(e) => Self::refuse(&mut self.apps[i], e, &strerror(e)),
                            }
                        }
                    }
                }
            }
            State::Connecting => {
                let c = self.apps[i].chan.unwrap();
                let r = match self.g.connect_poll(c) {
                    Ok(false) if self.apps[i].since.elapsed() > CONNECT => Err(-libc::ETIMEDOUT),
                    r => r,
                };
                match r {
                    Ok(false) => {}
                    Ok(true) => {
                        let max = self.g.max_record(c);
                        let a = &mut self.apps[i];
                        a.max_record = max;
                        Self::reply(a, 0, max as u32);
                        a.state = State::Open;
                        Self::log(a, "open");
                        progress = true;
                    }
                    Err(e) => {
                        self.close_chan(i);
                        Self::refuse(&mut self.apps[i], e, &strerror(e));
                        progress = true;
                    }
                }
            }
            State::Open => progress |= self.step_open(i),
            State::Closing => {}
        }
        let a = &mut self.apps[i];
        progress |= Self::write_app(a);
        if a.state == State::Closing && (a.out.is_empty() || a.app_eof) {
            a.done = true;
        }
        if a.done {
            self.close_chan(i);
        }
        progress
    }

    fn step_open(&mut self, i: usize) -> bool {
        let mut progress = false;
        let c = self.apps[i].chan.unwrap();
        // app -> channel
        loop {
            let a = &mut self.apps[i];
            if a.chan_gone {
                break;
            }
            if a.pending.is_none() {
                match take_frame(&mut a.inbuf, a.max_record) {
                    Err(()) => {
                        Self::log(a, "record longer than the channel takes: closing");
                        a.app_eof = true;
                        a.inbuf.clear();
                        break;
                    }
                    Ok(None) => break,
                    Ok(Some(r)) => a.pending = Some(r),
                }
            }
            let rec = a.pending.as_ref().unwrap();
            match self.g.send(c, rec, 0) {
                Ok(()) => {
                    self.apps[i].pending = None;
                    progress = true;
                }
                Err(e) if e == -libc::ETIMEDOUT => break,
                Err(_) => {
                    self.apps[i].chan_gone = true;
                    break;
                }
            }
        }
        // channel -> app, while the app keeps up
        while !self.apps[i].chan_gone && self.apps[i].out.len() < OUT_HIGH {
            let mut buf = std::mem::take(&mut self.rbuf);
            buf.resize(MAX_RECORD, 0);
            let r = self.g.recv(c, &mut buf, 0);
            match r {
                Ok(n) => {
                    frame(&mut self.apps[i].out, &buf[..n]);
                    progress = true;
                }
                Err(e) if e == -libc::ETIMEDOUT => {}
                Err(_) => self.apps[i].chan_gone = true,
            }
            buf.truncate(READ_CHUNK);
            self.rbuf = buf;
            if r.is_err() {
                break;
            }
        }
        let a = &mut self.apps[i];
        if a.app_eof && a.pending.is_none() {
            // The app closed: that closes the channel.
            Self::log(a, "closed by the app");
            a.done = true;
            progress = true;
        } else if a.chan_gone {
            // The peer closed: deliver what is left, then close the socket.
            Self::log(a, "closed by the peer");
            a.state = State::Closing;
            progress = true;
        }
        progress
    }

    fn accept(&mut self, lsock: c_int) {
        loop {
            // SAFETY: accept on our listening socket.
            let fd = unsafe {
                libc::accept4(
                    lsock,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    libc::SOCK_CLOEXEC,
                )
            };
            if fd < 0 {
                return;
            }
            if self.apps.len() >= MAX_APPS {
                // SAFETY: our fd.
                unsafe { libc::close(fd) };
                continue;
            }
            let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
            let mut cl = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
            // SAFETY: SO_PEERCRED fills a ucred.
            unsafe {
                libc::getsockopt(
                    fd,
                    libc::SOL_SOCKET,
                    libc::SO_PEERCRED,
                    (&mut cred as *mut libc::ucred).cast(),
                    &mut cl,
                )
            };
            self.apps.push(App {
                fd,
                uid: cred.uid,
                pid: cred.pid,
                state: State::Hello,
                chan: None,
                peer: String::new(),
                since: Instant::now(),
                max_record: 0,
                inbuf: Vec::new(),
                pending: None,
                out: Vec::new(),
                out_off: 0,
                app_eof: false,
                chan_gone: false,
                done: false,
            });
        }
    }
}

fn open_socket(path: &str) -> Result<c_int, String> {
    let cpath = CString::new(path).map_err(|_| "bad socket path")?;
    let mut a: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    a.sun_family = libc::AF_UNIX as libc::sa_family_t;
    if path.len() >= a.sun_path.len() {
        return Err(format!("{path}: path too long"));
    }
    for (d, s) in a.sun_path.iter_mut().zip(path.bytes()) {
        *d = s as libc::c_char;
    }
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
            || libc::chmod(cpath.as_ptr(), 0o660) != 0
            || libc::listen(fd, 16) != 0
        {
            return Err(format!("{path}: {}", std::io::Error::last_os_error()));
        }
        Ok(fd)
    }
}

fn usage() -> i32 {
    eprintln!("usage: g2g-broker [-p peers] [-s socket]");
    2
}

/// The broker's main: never returns unless setup fails.
pub fn run(args: &[String]) -> i32 {
    let mut peers: Option<String> = None;
    let mut path = SOCKET.to_owned();
    let mut it = args.iter().skip(1);
    while let Some(a) = it.next() {
        let Some(v) = it.next() else { return usage() };
        match a.as_str() {
            "-p" => peers = Some(v.clone()),
            "-s" => path = v.clone(),
            _ => return usage(),
        }
    }
    // SAFETY: ignoring SIGPIPE; sends use MSG_NOSIGNAL anyway.
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_IGN) };
    let lsock = match open_socket(&path) {
        Ok(fd) => fd,
        Err(e) => {
            eprintln!("g2g-broker: {e}");
            return 1;
        }
    };
    let g = match G2g::open(peers.as_deref()) {
        Ok(g) => g,
        Err(e) => {
            eprintln!("g2g-broker: g2g: {}", strerror(e));
            return 1;
        }
    };
    eprintln!("g2g-broker: apps connect at {path}");
    let mut b = Broker {
        g,
        apps: Vec::new(),
        rbuf: vec![0; READ_CHUNK],
    };
    loop {
        b.accept(lsock);
        let mut progress = false;
        for i in 0..b.apps.len() {
            progress |= b.step(i);
        }
        b.apps.retain(|a| {
            if a.done {
                // SAFETY: our fd.
                unsafe { libc::close(a.fd) };
            }
            !a.done
        });

        let mut pfd = vec![libc::pollfd {
            fd: lsock,
            events: libc::POLLIN,
            revents: 0,
        }];
        for a in &b.apps {
            let mut ev = 0;
            if !a.app_eof && a.inbuf.len() < MAX_RECORD + 4 {
                ev |= libc::POLLIN;
            }
            if a.out_off < a.out.len() {
                ev |= libc::POLLOUT;
            }
            pfd.push(libc::pollfd {
                fd: a.fd,
                events: ev,
                revents: 0,
            });
        }
        // The channels have no poll(): when idle, look again within 1 ms.
        // SAFETY: pfd is a valid array of pollfd.
        unsafe {
            libc::poll(
                pfd.as_mut_ptr(),
                pfd.len() as libc::nfds_t,
                if progress { 0 } else { 1 },
            )
        };
    }
}

/// For the C mock tests.
///
/// # Safety
/// `argv` must hold `argc` valid C strings.
#[cfg(feature = "mock")]
#[no_mangle]
pub unsafe extern "C" fn g2g_broker_main(argc: c_int, argv: *const *const libc::c_char) -> c_int {
    let args: Vec<String> = (0..argc as usize)
        .map(|i| CStr::from_ptr(*argv.add(i)).to_string_lossy().into_owned())
        .collect();
    run(&args)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_split_anywhere() {
        let mut wire = Vec::new();
        frame(&mut wire, b"hello");
        frame(&mut wire, b"");
        frame(&mut wire, &[7; 300]);
        let mut buf = Vec::new();
        let mut got = Vec::new();
        for b in wire {
            buf.push(b);
            while let Some(r) = take_frame(&mut buf, 1000).unwrap() {
                got.push(r);
            }
        }
        assert_eq!(got, vec![b"hello".to_vec(), vec![], vec![7; 300]]);
        let mut big = Vec::new();
        frame(&mut big, &[0; 50]);
        assert!(take_frame(&mut big, 49).is_err());
    }
}
