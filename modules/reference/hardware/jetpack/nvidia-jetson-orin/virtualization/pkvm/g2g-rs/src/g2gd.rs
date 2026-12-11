// SPDX-FileCopyrightText: 2022-2026 TII (SSRC) and the Ghaf contributors
// SPDX-License-Identifier: Apache-2.0

//! g2gd: a VM's one g2g process. The pKVM mailbox is one per VM, so one
//! process must hold /dev/pkvm-g2g for everything else in the VM. The same
//! program runs in every VM, and a VM can use and offer services at once.
//!
//! ```text
//! g2gd [-p peers] [-a apps-socket] [-S service=socket]...
//! ```
//!
//! **Out:** a local app connects to the apps socket (default
//! /run/g2gd/apps.sock; who may is up to its permissions) and asks for a
//! service on a peer VM. g2gd opens a g2g channel there and relays records.
//!
//! **In:** a channel arrives from a peer VM for a service this VM offers (`-S
//! name=socket`). g2gd connects to that service's local socket, tells it which
//! VM is asking, and relays records. A peer can only ask for services that are
//! listed here, and only peers in the g2g whitelist get a channel at all.
//!
//! Local sockets carry frames: a u32 little-endian length and that many bytes.
//!
//! ```text
//! app -> g2gd      first: u32 nr_pages (2..512), peer, '\0', service
//! g2gd -> app      first: i32 status (0 or -errno), u32 max_record
//! g2gd -> service  first: u32 max_record, the peer VM's name
//! then, both ways: one frame per record, at most max_record bytes
//! ```
//!
//! On the channel, before any record of the app's, the two g2gd exchange the
//! service: "g2gd1\0" + service name, answered by an i32 status (-ENOENT: no
//! such service, -ECONNREFUSED: it is not running).
//!
//! Either local end closes its socket to end the conversation. g2gd closes a
//! channel only once the peer has read everything sent on it (or after a few
//! seconds), so the last records are never lost. g2gd does not look inside
//! records.

use std::collections::HashMap;
#[cfg(feature = "mock")]
use std::ffi::CStr;
#[cfg(feature = "mock")]
use std::os::raw::c_int;
use std::time::{Duration, Instant};

use crate::stream::{self, Stream};
use crate::{strerror, ChanId, G2g, MAX_RECORD};

pub const APPS_SOCKET: &str = "/run/g2gd/apps.sock";
const MAGIC: &[u8] = b"g2gd1\0";
const NAME_MAX: usize = 63;
const SERVICE_MAX: usize = 31;
const MAX_LINKS: usize = 64;
const SETUP: Duration = Duration::from_secs(10); // to open a channel and agree on the service
const CLOSE_WAIT: Duration = Duration::from_secs(5); // for the peer to read what we sent
const OUT_HIGH: usize = 256 * 1024; // stop reading the channel above this much unsent locally
const IN_CAP: usize = MAX_RECORD + 4;

fn valid_service(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= SERVICE_MAX
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

#[derive(PartialEq, Eq, Debug, Clone, Copy)]
enum St {
    Hello,       // out: waiting for the app's first frame
    Connecting,  // out: channel offered, waiting for the peer to accept
    AwaitStatus, // out: service asked, waiting for the peer g2gd's answer
    AwaitSvc,    // in: waiting for the peer g2gd to name the service
    Open,        // relaying
    Draining,    // closing the channel once the peer has read everything
    LocalFlush,  // the channel is gone: deliver what is left locally, then close
    Done,
}

struct Link {
    out: bool, // opened by a local app (else by a peer VM)
    st: St,
    local: Option<Stream>,
    who: String, // the app (pid/uid) or the service, for logs
    chan: Option<ChanId>,
    peer: String,
    service: String,
    since: Instant,
    max_record: usize,
    pending: Option<Vec<u8>>, // a record for the channel, waiting for room
    chan_gone: bool,
}

impl Link {
    fn new(out: bool, st: St, local: Option<Stream>, who: String, chan: Option<ChanId>) -> Link {
        Link {
            out,
            st,
            local,
            who,
            chan,
            peer: String::new(),
            service: String::new(),
            since: Instant::now(),
            max_record: 0,
            pending: None,
            chan_gone: false,
        }
    }

    fn log(&self, msg: &str) {
        let (dir, peer) = if self.out {
            ("->", self.peer.as_str())
        } else {
            ("<-", self.peer.as_str())
        };
        let svc = if self.service.is_empty() {
            "?"
        } else {
            self.service.as_str()
        };
        eprintln!("g2gd: {} {dir} {peer}:{svc}: {msg}", self.who);
    }

    fn reply(&mut self, status: i32, max_record: u32) {
        let mut r = [0u8; 8];
        r[..4].copy_from_slice(&status.to_le_bytes());
        r[4..].copy_from_slice(&max_record.to_le_bytes());
        if let Some(l) = self.local.as_mut() {
            l.push_frame(&r);
        }
    }
}

struct G2gd {
    g: G2g,
    services: HashMap<String, String>, // name -> local socket
    links: Vec<Link>,
    scratch: Vec<u8>,
}

impl G2gd {
    /// Out: the app is told and the link ends.
    fn refuse(l: &mut Link, status: i32, why: &str) {
        l.log(&format!("refused: {why}"));
        l.reply(status, 0);
        l.st = St::LocalFlush;
    }

    fn close_chan(&mut self, i: usize) {
        if let Some(c) = self.links[i].chan.take() {
            self.g.close(c);
        }
    }

    /// Starts closing the channel gracefully.
    fn drain(l: &mut Link) {
        l.st = St::Draining;
        l.since = Instant::now();
    }

    fn step(&mut self, i: usize) -> bool {
        let mut progress = false;
        if let Some(l) = self.links[i].local.as_mut() {
            progress |= l.read_some(&mut self.scratch, IN_CAP);
        }
        let st = self.links[i].st;
        match st {
            St::Hello => progress |= self.step_hello(i),
            St::Connecting | St::AwaitStatus => progress |= self.step_setup(i),
            St::AwaitSvc => progress |= self.step_await_svc(i),
            St::Open => progress |= self.step_open(i),
            St::Draining => progress |= self.step_draining(i),
            St::LocalFlush | St::Done => {}
        }
        let l = &mut self.links[i];
        if let Some(s) = l.local.as_mut() {
            progress |= s.flush();
        }
        if l.st == St::LocalFlush && l.local.as_ref().is_none_or(|s| s.unsent() == 0 || s.eof) {
            l.st = St::Done;
        }
        if l.st == St::Done {
            self.close_chan(i);
            self.links[i].local = None;
        }
        progress
    }

    fn step_hello(&mut self, i: usize) -> bool {
        let l = &mut self.links[i];
        let s = l.local.as_mut().unwrap();
        let f = match s.take_frame(4 + NAME_MAX + 1 + SERVICE_MAX) {
            Err(()) => {
                Self::refuse(l, -libc::EPROTO, "bad first frame");
                return true;
            }
            Ok(None) => {
                if s.eof {
                    l.st = St::Done;
                    return true;
                }
                return false;
            }
            Ok(Some(f)) => f,
        };
        let parsed = (|| {
            let pages = u32::from_le_bytes(f.get(..4)?.try_into().ok()?);
            let rest = std::str::from_utf8(f.get(4..)?).ok()?;
            let (peer, service) = rest.split_once('\0')?;
            Some((pages, peer.to_owned(), service.to_owned()))
        })();
        let Some((pages, peer, service)) = parsed else {
            Self::refuse(l, -libc::EINVAL, "bad first frame");
            return true;
        };
        l.peer = peer;
        l.service = service;
        if l.peer.is_empty() || l.peer.len() > NAME_MAX || !valid_service(&l.service) {
            Self::refuse(l, -libc::EINVAL, "bad peer or service name");
            return true;
        }
        let peer = l.peer.clone();
        match self.g.connect_begin(&peer, pages) {
            Ok(c) => {
                let l = &mut self.links[i];
                l.chan = Some(c);
                l.st = St::Connecting;
                l.since = Instant::now();
            }
            Err(e) => Self::refuse(&mut self.links[i], e, &strerror(e)),
        }
        true
    }

    /// Out: opening the channel and agreeing on the service.
    fn step_setup(&mut self, i: usize) -> bool {
        let c = self.links[i].chan.unwrap();
        let fail = |me: &mut Self, e: i32| {
            me.close_chan(i);
            Self::refuse(&mut me.links[i], e, &strerror(e));
            true
        };
        if self.links[i].since.elapsed() > SETUP {
            return fail(self, -libc::ETIMEDOUT);
        }
        if self.links[i].local.as_ref().is_some_and(|s| s.eof) {
            self.links[i].st = St::Done; // the app gave up
            return true;
        }
        if self.links[i].st == St::Connecting {
            match self.g.connect_poll(c) {
                Ok(false) => return false,
                Ok(true) => {
                    let mut h = MAGIC.to_vec();
                    h.extend_from_slice(self.links[i].service.as_bytes());
                    self.links[i].pending = Some(h);
                    self.links[i].st = St::AwaitStatus;
                }
                Err(e) => return fail(self, e),
            }
        }
        // AwaitStatus: send the service name, then read the answer.
        if let Some(h) = self.links[i].pending.as_ref() {
            match self.g.send(c, h, 0) {
                Ok(()) => self.links[i].pending = None,
                Err(e) if e == -libc::ETIMEDOUT => return false,
                Err(e) => return fail(self, e),
            }
        }
        let mut buf = [0u8; 16];
        match self.g.recv(c, &mut buf, 0) {
            Err(e) if e == -libc::ETIMEDOUT => false,
            Err(e) => fail(
                self,
                if e == -libc::EMSGSIZE {
                    -libc::EPROTO
                } else {
                    e
                },
            ),
            Ok(n) if n != 4 => fail(self, -libc::EPROTO),
            Ok(_) => {
                let status = i32::from_le_bytes(buf[..4].try_into().unwrap());
                if status != 0 {
                    return fail(self, status);
                }
                let max = self.g.max_record(c);
                let l = &mut self.links[i];
                l.max_record = max;
                l.reply(0, max as u32);
                l.st = St::Open;
                l.log("open");
                true
            }
        }
    }

    /// In: the peer g2gd names the service.
    fn step_await_svc(&mut self, i: usize) -> bool {
        let c = self.links[i].chan.unwrap();
        if self.links[i].since.elapsed() > SETUP {
            self.links[i].log("no service named in time");
            self.links[i].st = St::Done;
            return true;
        }
        let mut buf = [0u8; 64];
        let n = match self.g.recv(c, &mut buf, 0) {
            Err(e) if e == -libc::ETIMEDOUT => return false,
            Err(_) => {
                self.links[i].st = St::Done;
                return true;
            }
            Ok(n) => n,
        };
        let svc = buf[..n]
            .strip_prefix(MAGIC)
            .and_then(|s| std::str::from_utf8(s).ok())
            .unwrap_or("");
        let l = &mut self.links[i];
        l.service = svc.to_owned();
        let status = if !valid_service(svc) {
            -libc::EPROTO
        } else {
            match self.services.get(svc) {
                None => -libc::ENOENT,
                Some(path) => match stream::connect(path) {
                    Err(_) => -libc::ECONNREFUSED,
                    Ok(fd) => {
                        let mut s = Stream::new(fd);
                        let max = self.g.max_record(c);
                        let mut first = (max as u32).to_le_bytes().to_vec();
                        first.extend_from_slice(l.peer.as_bytes());
                        s.push_frame(&first);
                        l.local = Some(s);
                        l.max_record = max;
                        0
                    }
                },
            }
        };
        l.pending = Some(status.to_le_bytes().to_vec());
        if status == 0 {
            l.who = "service".to_owned();
            l.st = St::Open;
            l.log("open");
        } else {
            l.log(&format!("refused: {}", strerror(status)));
            Self::drain(l); // send the answer, let the peer read it, then close
        }
        true
    }

    fn step_open(&mut self, i: usize) -> bool {
        let mut progress = false;
        let c = self.links[i].chan.unwrap();
        // local -> channel
        loop {
            let l = &mut self.links[i];
            if l.chan_gone {
                break;
            }
            if l.pending.is_none() {
                let s = l.local.as_mut().unwrap();
                match s.take_frame(l.max_record) {
                    Err(()) => {
                        s.eof = true;
                        l.log("record longer than the channel takes: closing");
                        break;
                    }
                    Ok(None) => break,
                    Ok(Some(r)) => l.pending = Some(r),
                }
            }
            match self.g.send(c, self.links[i].pending.as_ref().unwrap(), 0) {
                Ok(()) => {
                    self.links[i].pending = None;
                    progress = true;
                }
                Err(e) if e == -libc::ETIMEDOUT => break,
                Err(_) => {
                    self.links[i].chan_gone = true;
                    break;
                }
            }
        }
        // channel -> local, while the local end keeps up
        while !self.links[i].chan_gone && self.links[i].local.as_ref().unwrap().unsent() < OUT_HIGH
        {
            let mut buf = std::mem::take(&mut self.scratch);
            buf.resize(MAX_RECORD, 0);
            let r = self.g.recv(c, &mut buf, 0);
            if let Ok(n) = r {
                self.links[i].local.as_mut().unwrap().push_frame(&buf[..n]);
                progress = true;
            } else if r != Err(-libc::ETIMEDOUT) {
                self.links[i].chan_gone = true;
            }
            buf.truncate(64 * 1024);
            self.scratch = buf;
            if r.is_err() {
                break;
            }
        }
        let l = &mut self.links[i];
        let s = l.local.as_ref().unwrap();
        if l.chan_gone {
            l.log("closed by the peer");
            l.st = St::LocalFlush;
            progress = true;
        } else if s.eof && l.pending.is_none() {
            l.log("closed here");
            Self::drain(l);
            progress = true;
        }
        progress
    }

    /// Closing the channel: first everything sent must be read.
    fn step_draining(&mut self, i: usize) -> bool {
        let c = self.links[i].chan.unwrap();
        if let Some(p) = self.links[i].pending.as_ref() {
            match self.g.send(c, p, 0) {
                Ok(()) => self.links[i].pending = None,
                Err(e) if e == -libc::ETIMEDOUT && self.links[i].since.elapsed() < CLOSE_WAIT => {
                    return false
                }
                Err(_) => {
                    self.links[i].st = St::Done;
                    return true;
                }
            }
        }
        match self.g.sent_all(c) {
            Ok(false) if self.links[i].since.elapsed() < CLOSE_WAIT => false,
            _ => {
                self.links[i].st = St::Done;
                true
            }
        }
    }
}

fn usage() -> i32 {
    eprintln!("usage: g2gd [-p peers] [-a apps-socket] [-S service=socket]...");
    2
}

/// g2gd's main: never returns unless setup fails.
pub fn run(args: &[String]) -> i32 {
    let mut peers: Option<String> = None;
    let mut apps = APPS_SOCKET.to_owned();
    let mut services = HashMap::new();
    let mut it = args.iter().skip(1);
    while let Some(a) = it.next() {
        let Some(v) = it.next() else { return usage() };
        match a.as_str() {
            "-p" => peers = Some(v.clone()),
            "-a" => apps = v.clone(),
            "-S" => match v.split_once('=') {
                Some((name, path)) if valid_service(name) && !path.is_empty() => {
                    services.insert(name.to_owned(), path.to_owned());
                }
                _ => {
                    eprintln!("g2gd: bad -S {v}");
                    return usage();
                }
            },
            _ => return usage(),
        }
    }
    // SAFETY: ignoring SIGPIPE; sends use MSG_NOSIGNAL anyway.
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_IGN) };
    let lsock = match stream::listen(&apps, 0o660) {
        Ok(fd) => fd,
        Err(e) => {
            eprintln!("g2gd: {e}");
            return 1;
        }
    };
    let g = match G2g::open(peers.as_deref()) {
        Ok(g) => g,
        Err(e) => {
            eprintln!("g2gd: g2g: {}", strerror(e));
            return 1;
        }
    };
    let mut names: Vec<&String> = services.keys().collect();
    names.sort();
    eprintln!(
        "g2gd: apps connect at {apps}; offering: {}",
        if names.is_empty() {
            "nothing".to_owned()
        } else {
            names
                .iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        }
    );
    let mut d = G2gd {
        g,
        services,
        links: Vec::new(),
        scratch: vec![0; 64 * 1024],
    };

    loop {
        let mut progress = false;
        while d.links.len() < MAX_LINKS {
            let Some((fd, cred)) = stream::accept(lsock) else {
                break;
            };
            let who = format!("app pid {} uid {}", cred.pid, cred.uid);
            d.links
                .push(Link::new(true, St::Hello, Some(Stream::new(fd)), who, None));
            progress = true;
        }
        while d.links.len() < MAX_LINKS {
            let Ok(c) = d.g.listen(0) else { break };
            let mut l = Link::new(false, St::AwaitSvc, None, "service".to_owned(), Some(c));
            l.peer = d.g.chan_peer(c).to_owned();
            d.links.push(l);
            progress = true;
        }
        for i in 0..d.links.len() {
            progress |= d.step(i);
        }
        d.links.retain(|l| l.st != St::Done);

        let mut pfd = vec![libc::pollfd {
            fd: lsock,
            events: libc::POLLIN,
            revents: 0,
        }];
        for l in &d.links {
            if let Some(s) = &l.local {
                pfd.push(libc::pollfd {
                    fd: s.fd,
                    events: s.events(IN_CAP),
                    revents: 0,
                });
            }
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
pub unsafe extern "C" fn g2gd_main(argc: c_int, argv: *const *const libc::c_char) -> c_int {
    let args: Vec<String> = (0..argc as usize)
        .map(|i| CStr::from_ptr(*argv.add(i)).to_string_lossy().into_owned())
        .collect();
    run(&args)
}

#[cfg(test)]
mod tests {
    #[test]
    fn service_names() {
        assert!(super::valid_service("llm"));
        assert!(super::valid_service("cuda_v2-x"));
        for bad in ["", "LLM", "a/b", "a b", &"x".repeat(32)] {
            assert!(!super::valid_service(bad), "{bad}");
        }
    }
}
