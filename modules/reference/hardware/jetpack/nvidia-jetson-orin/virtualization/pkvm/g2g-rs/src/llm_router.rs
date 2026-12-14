// SPDX-FileCopyrightText: 2022-2026 TII (SSRC) and the Ghaf contributors
// SPDX-License-Identifier: Apache-2.0

//! g2g-llm-router: the GPU VM's `llm` service. g2gd hands it every session a
//! peer VM opens for `llm`, together with that VM's name; the router passes
//! each VM's sessions to that VM's own worker process (g2g-llm-worker).
//!
//! ```text
//! g2g-llm-router -d g2gd-user -w vm=user [-w vm=user ...] [-i sessions-socket] [-s workers-socket]
//! ```
//!
//! It has no access to g2g: sessions come from g2gd over a unix socket
//! (default /run/g2g-llm/sessions.sock), and only a peer running as the
//! g2gd user (`-d`, checked with SO_PEERCRED) is accepted there. Workers
//! connect to the workers socket, and one is trusted for a VM only if it runs
//! as that VM's user (`-w`). Workers run in parallel, and each runs as many
//! of its VM's sessions at once as it has slots (it says how many when it
//! connects); a VM's further sessions wait for a free slot.
//!
//! The router never touches the model or the GPU, and does not interpret
//! requests: the worker checks them.
//!
//! From g2gd (stream frames, see g2gd): first `u32 max_record` + the VM's name,
//! then the client's records; back to it, the answer records 'T' 'X' 'E' of
//! g2g-llm/proto.h, 'E' last.
//!
//! With the workers (g2g-llm/wire.h), a SOCK_SEQPACKET socket, each message
//! starting with a type byte and, but for the hello, the session's slot:
//!   worker -> router: 'H' + slot count + VM name once; then per session
//!                     'T' 'X' 'E'.
//!   router -> worker: 'S' a session starts; 'D' + bytes from the client;
//!                     'A' the client is gone (the worker still ends with 'E').

#[cfg(feature = "mock")]
use std::ffi::CStr;
use std::os::raw::c_int;
use std::time::{Duration, Instant};

use crate::stream::{self, Stream};
use crate::{strerror, MAX_RECORD};

pub const SESSIONS_SOCKET: &str = "/run/g2g-llm/sessions.sock";
const WIRE_SOCKET: &str = "/run/g2g-llm/workers.sock";
const WIRE_MAX: usize = 64 * 1024; // largest worker message, type and slot bytes included
const WIRE_MAX_SLOTS: u8 = 8;
const W_HELLO: u8 = b'H';
const W_START: u8 = b'S';
const W_DATA: u8 = b'D';
const W_ABORT: u8 = b'A';

// g2g-llm/proto.h
const REC_TEXT: u8 = b'T';
const REC_ERROR: u8 = b'X';
const REC_END: u8 = b'E';

const MAX_WORKERS: usize = 16;
const MAX_SESSIONS: usize = 32;
const MAX_WAITING: usize = 4; // sessions of one VM waiting for a free slot
const MAX_CONNS: usize = 8; // worker connections that have not said hello
const HELLO: Duration = Duration::from_millis(5000);
const WORKER_WAIT: Duration = Duration::from_millis(120_000); // a worker can take a while to load its model
const OUT_CAP: usize = 4 << 20; // an answer g2gd does not take: its client is stuck
const IN_CAP: usize = MAX_RECORD + 4;

/// struct llm_done of proto.h: status, n_prompt, n_gen, prompt_ms, gen_ms.
fn llm_done(status: i32) -> [u8; 20] {
    let mut d = [0u8; 20];
    d[..4].copy_from_slice(&status.to_ne_bytes());
    d
}

fn errno() -> i32 {
    std::io::Error::last_os_error()
        .raw_os_error()
        .unwrap_or(libc::EIO)
}

fn close_fd(fd: c_int) {
    // SAFETY: fd is ours.
    unsafe { libc::close(fd) };
}

/// A message to a worker, without waiting. Ok, or the errno (EAGAIN: full).
fn wsend(fd: c_int, buf: &[u8]) -> Result<(), i32> {
    // SAFETY: a plain send of buf.
    let n = unsafe {
        libc::send(
            fd,
            buf.as_ptr().cast(),
            buf.len(),
            libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL,
        )
    };
    if n == buf.len() as isize {
        Ok(())
    } else {
        Err(if n < 0 { errno() } else { libc::EIO })
    }
}

/// A message from a worker, without waiting: Ok(None) if there is none yet,
/// Ok(Some(0)) if it hung up.
fn wrecv(fd: c_int, buf: &mut [u8]) -> Result<Option<usize>, i32> {
    // SAFETY: a plain recv into buf.
    let n = unsafe { libc::recv(fd, buf.as_mut_ptr().cast(), buf.len(), libc::MSG_DONTWAIT) };
    if n >= 0 {
        return Ok(Some(n as usize));
    }
    match errno() {
        libc::EAGAIN => Ok(None),
        e => Err(e),
    }
}

struct Worker {
    vm: String,
    uid: u32,
    fd: Option<c_int>,       // None: not connected
    slots: Vec<Option<u64>>, // the session in each slot, as many as the worker runs at once
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum State {
    Hello,   // waiting for g2gd to say which VM it is
    Queued,  // waiting for a free slot of its VM's worker
    Active,  // the worker is serving it
    Aborted, // the client is gone; waiting for the worker's 'E'
    Closing, // the worker is done; flushing to g2gd, then closing
}

struct Session {
    id: u64,
    s: Stream,
    vm: String,
    w: Option<usize>,
    slot: u8,
    state: State,
    since: Instant,
    start_pending: bool,
    abort_pending: bool,
    done: bool,
    input: Vec<u8>, // one client record, being passed to the worker
    in_off: usize,
}

struct Conn {
    fd: c_int,
    since: Instant,
}

struct Router {
    workers: Vec<Worker>,
    sessions: Vec<Session>,
    conns: Vec<Conn>,
    next_id: u64,
    g2gd_uid: u32,
    scratch: Vec<u8>,
    wbuf: Vec<u8>,
}

impl Router {
    fn log(&self, s: Option<&Session>, msg: &str) {
        match s {
            Some(s) => {
                let vm = if s.vm.is_empty() { "?" } else { s.vm.as_str() };
                eprintln!("g2g-llm-router: session {} ({vm}): {msg}", s.id);
            }
            None => eprintln!("g2g-llm-router: {msg}"),
        }
    }

    fn find_worker(&self, vm: &str) -> Option<usize> {
        self.workers.iter().position(|w| w.vm == vm)
    }

    fn sess(&self, id: u64) -> Option<usize> {
        self.sessions.iter().position(|s| s.id == id && !s.done)
    }

    fn fail(&mut self, i: usize, status: i32, msg: &str) {
        self.log(Some(&self.sessions[i]), msg);
        let s = &mut self.sessions[i];
        let mut x = vec![REC_ERROR];
        x.extend_from_slice(msg.as_bytes());
        s.s.push_frame(&x);
        let mut e = vec![REC_END];
        e.extend_from_slice(&llm_done(status));
        s.s.push_frame(&e);
        s.input = Vec::new();
        s.state = State::Closing;
    }

    fn worker_down(&mut self, w: usize, why: &str) {
        self.log(
            None,
            &format!(
                "worker for {}: {why}; it will have to reconnect",
                self.workers[w].vm
            ),
        );
        if let Some(fd) = self.workers[w].fd.take() {
            close_fd(fd);
        }
        let vm = self.workers[w].vm.clone();
        for sid in std::mem::take(&mut self.workers[w].slots)
            .into_iter()
            .flatten()
        {
            let Some(i) = self.sess(sid) else { continue };
            if self.sessions[i].state == State::Active {
                self.fail(i, -libc::EIO, &format!("the worker for {vm} failed"));
            } else {
                self.sessions[i].done = true; // aborted: the client is gone anyway
            }
        }
    }

    fn client_gone(&mut self, i: usize) {
        self.log(Some(&self.sessions[i]), "the client went away");
        let s = &mut self.sessions[i];
        if s.state == State::Active {
            s.state = State::Aborted;
            s.abort_pending = true;
        } else {
            s.done = true;
        }
    }

    /// One step of a session, without waiting. True if anything moved.
    fn step(&mut self, i: usize) -> bool {
        let mut progress = self.sessions[i].s.read_some(&mut self.scratch, IN_CAP);
        match self.sessions[i].state {
            State::Hello => progress |= self.step_hello(i),
            State::Queued => progress |= self.step_queued(i),
            State::Active => progress |= self.step_active(i),
            State::Aborted => progress |= self.step_aborted(i),
            State::Closing => {}
        }
        let s = &mut self.sessions[i];
        progress |= s.s.flush();
        if s.state == State::Closing && (s.s.unsent() == 0 || s.s.eof) {
            s.done = true;
        }
        progress
    }

    fn step_hello(&mut self, i: usize) -> bool {
        let s = &mut self.sessions[i];
        let f = match s.s.take_frame(4 + 63) {
            Ok(Some(f)) if f.len() > 4 => f,
            Ok(None) if !s.s.eof => return false,
            _ => {
                s.done = true;
                return true;
            }
        };
        let vm = String::from_utf8_lossy(&f[4..]).into_owned();
        s.vm = vm.clone();
        let Some(w) = self.find_worker(&vm) else {
            self.fail(i, -libc::EACCES, &format!("{vm} has no worker on this VM"));
            return true;
        };
        let n = self
            .sessions
            .iter()
            .filter(|x| !x.done && x.w == Some(w) && x.state == State::Queued)
            .count();
        if n >= MAX_WAITING {
            let vm = self.workers[w].vm.clone();
            self.fail(i, -libc::EBUSY, &format!("too many requests from {vm}"));
            return true;
        }
        let s = &mut self.sessions[i];
        s.w = Some(w);
        s.state = State::Queued;
        s.since = Instant::now();
        self.log(Some(&self.sessions[i]), "new");
        true
    }

    fn step_queued(&mut self, i: usize) -> bool {
        let w = self.sessions[i].w.unwrap();
        if self.sessions[i].s.eof {
            self.sessions[i].done = true; // gone before it started
            return true;
        }
        let free = self.workers[w].slots.iter().position(|x| x.is_none());
        if let (Some(_), Some(slot)) = (self.workers[w].fd, free) {
            let s = &mut self.sessions[i];
            s.state = State::Active;
            s.slot = slot as u8;
            s.start_pending = true;
            self.workers[w].slots[slot] = Some(s.id);
            self.log(Some(&self.sessions[i]), &format!("slot {slot}"));
            self.step_active(i);
            return true;
        }
        if self.sessions[i].since.elapsed() > WORKER_WAIT {
            let vm = self.workers[w].vm.clone();
            self.fail(
                i,
                -libc::EAGAIN,
                &format!("no worker for {vm} is available"),
            );
            return true;
        }
        false
    }

    fn step_active(&mut self, i: usize) -> bool {
        let mut progress = false;
        let w = self.sessions[i].w.unwrap();
        let Some(fd) = self.workers[w].fd else {
            return false;
        };
        if self.sessions[i].start_pending {
            match wsend(fd, &[W_START, self.sessions[i].slot]) {
                Ok(()) => {
                    self.sessions[i].start_pending = false;
                    progress = true;
                }
                Err(libc::EAGAIN) => return false,
                Err(e) => {
                    self.worker_down(w, &strerror(-e));
                    return true;
                }
            }
        }
        // client -> worker, a record at a time, in chunks the socket takes
        loop {
            let s = &mut self.sessions[i];
            if s.in_off == s.input.len() {
                match s.s.take_frame(MAX_RECORD) {
                    Ok(Some(f)) => {
                        s.input = f;
                        s.in_off = 0;
                        progress = true;
                    }
                    Ok(None) => break,
                    Err(()) => {
                        s.s.eof = true;
                        break;
                    }
                }
                if s.input.is_empty() {
                    continue;
                }
            }
            let k = (s.input.len() - s.in_off).min(WIRE_MAX - 2);
            self.wbuf.clear();
            self.wbuf.push(W_DATA);
            self.wbuf.push(s.slot);
            self.wbuf
                .extend_from_slice(&s.input[s.in_off..s.in_off + k]);
            match wsend(fd, &self.wbuf) {
                Ok(()) => {
                    self.sessions[i].in_off += k;
                    progress = true;
                }
                Err(libc::EAGAIN) => break,
                Err(e) => {
                    self.worker_down(w, &strerror(-e));
                    return true;
                }
            }
        }
        let s = &self.sessions[i];
        if s.s.eof && s.s.buffered() < 4 && s.in_off == s.input.len() {
            self.client_gone(i);
            return true;
        }
        progress
    }

    fn step_aborted(&mut self, i: usize) -> bool {
        if !self.sessions[i].abort_pending {
            return false;
        }
        let w = self.sessions[i].w.unwrap();
        let Some(fd) = self.workers[w].fd else {
            return false;
        };
        match wsend(fd, &[W_ABORT, self.sessions[i].slot]) {
            Ok(()) => {
                self.sessions[i].abort_pending = false;
                true
            }
            Err(libc::EAGAIN) => false,
            Err(e) => {
                self.worker_down(w, &strerror(-e));
                true
            }
        }
    }

    /// Everything the worker has sent so far: it is always read, so one
    /// session's slow client cannot hold up the other slots.
    fn handle_worker(&mut self, w: usize) {
        let mut buf = std::mem::take(&mut self.wbuf);
        buf.resize(WIRE_MAX, 0);
        while let Some(fd) = self.workers[w].fd {
            let n = match wrecv(fd, &mut buf) {
                Ok(None) => break,
                Ok(Some(0)) => {
                    self.worker_down(w, "disconnected");
                    break;
                }
                Ok(Some(n)) => n,
                Err(e) => {
                    self.worker_down(w, &strerror(-e));
                    break;
                }
            };
            if let Err(why) = self.worker_record(w, &buf[..n]) {
                self.worker_down(w, why);
                break;
            }
        }
        self.wbuf = buf;
    }

    fn worker_record(&mut self, w: usize, m: &[u8]) -> Result<(), &'static str> {
        let (typ, slot) = match m {
            [t, s, ..] => (*t, *s as usize),
            _ => return Err("sent a message that is too short"),
        };
        if typ != REC_TEXT && typ != REC_ERROR && typ != REC_END {
            return Err("sent a record of an unknown type");
        }
        let i = self.workers[w]
            .slots
            .get(slot)
            .copied()
            .flatten()
            .and_then(|id| self.sess(id))
            .ok_or("sent a record for a slot with no session")?;
        let s = &mut self.sessions[i];
        if s.state == State::Active {
            let mut r = Vec::with_capacity(m.len() - 1);
            r.push(typ);
            r.extend_from_slice(&m[2..]);
            s.s.push_frame(&r);
        }
        if typ == REC_END {
            self.workers[w].slots[slot] = None;
            if s.state == State::Active {
                s.input = Vec::new();
                s.state = State::Closing;
            } else {
                s.done = true;
            }
        } else if s.state == State::Active && s.s.unsent() > OUT_CAP {
            self.log(
                Some(&self.sessions[i]),
                "its client does not read the answer: stopping it",
            );
            let s = &mut self.sessions[i];
            s.state = State::Aborted;
            s.abort_pending = true;
        }
        Ok(())
    }

    fn handle_hello(&mut self, ci: usize) {
        let fd = self.conns[ci].fd;
        let mut buf = [0u8; 128];
        let n = match wrecv(fd, &mut buf) {
            Ok(None) => return,
            Ok(Some(n)) => n,
            Err(_) => 0,
        };
        self.conns.swap_remove(ci);
        if n < 3 || buf[0] != W_HELLO || n > 2 + 63 || !(1..=WIRE_MAX_SLOTS).contains(&buf[1]) {
            self.log(None, "a worker connection without a hello: dropped");
            close_fd(fd);
            return;
        }
        let n_slots = buf[1] as usize;
        let name = String::from_utf8_lossy(&buf[2..n]).into_owned();
        let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
        let mut cl = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        // SAFETY: SO_PEERCRED fills a ucred.
        let r = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&mut cred as *mut libc::ucred).cast(),
                &mut cl,
            )
        };
        let w = self.find_worker(&name);
        if r != 0 || w.is_none() || cred.uid != self.workers[w.unwrap()].uid {
            let why = if w.is_none() {
                "not a configured VM"
            } else {
                "not that VM's worker user"
            };
            self.log(
                None,
                &format!(
                    "rejected a worker for \"{name}\" running as uid {}: {why}",
                    cred.uid
                ),
            );
            close_fd(fd);
            return;
        }
        let w = w.unwrap();
        if self.workers[w].fd.is_some() {
            self.log(None, &format!("rejected a second worker for {name}"));
            close_fd(fd);
            return;
        }
        self.workers[w].fd = Some(fd);
        self.workers[w].slots = vec![None; n_slots];
        self.log(
            None,
            &format!(
                "worker for {name} connected (pid {}), {n_slots} session(s) at once",
                cred.pid
            ),
        );
    }
}

fn open_seqpacket(path: &str) -> Result<c_int, String> {
    let cpath = std::ffi::CString::new(path).map_err(|_| "bad socket path")?;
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
        let fd = libc::socket(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0);
        if fd < 0
            || libc::bind(
                fd,
                (&a as *const libc::sockaddr_un).cast(),
                std::mem::size_of_val(&a) as u32,
            ) != 0
            || libc::chmod(cpath.as_ptr(), 0o660) != 0
            || libc::listen(fd, MAX_CONNS as c_int) != 0
        {
            return Err(format!("{path}: {}", std::io::Error::last_os_error()));
        }
        Ok(fd)
    }
}

fn usage() -> i32 {
    eprintln!(
        "usage: g2g-llm-router -d g2gd-user -w vm=user [-w vm=user ...] [-i sessions-socket] [-s workers-socket]"
    );
    2
}

/// The router's main: never returns unless setup fails.
pub fn run(args: &[String]) -> i32 {
    let mut workers = Vec::new();
    let mut g2gd_uid = None;
    let mut sessions_path = SESSIONS_SOCKET.to_owned();
    let mut workers_path = WIRE_SOCKET.to_owned();
    let mut it = args.iter().skip(1);
    while let Some(a) = it.next() {
        let Some(v) = it.next() else { return usage() };
        let r = match a.as_str() {
            "-w" => v
                .split_once('=')
                .filter(|(vm, _)| !vm.is_empty() && vm.len() < 64)
                .ok_or_else(|| format!("bad -w {v}"))
                .and_then(|(vm, user)| {
                    if workers.len() == MAX_WORKERS || workers.iter().any(|w: &Worker| w.vm == vm) {
                        return Err(format!("bad -w {v}"));
                    }
                    let uid = stream::user_uid(user)?;
                    workers.push(Worker {
                        vm: vm.to_owned(),
                        uid,
                        fd: None,
                        slots: Vec::new(),
                    });
                    Ok(())
                }),
            "-d" => stream::user_uid(v).map(|u| g2gd_uid = Some(u)),
            "-i" => {
                sessions_path = v.clone();
                Ok(())
            }
            "-s" => {
                workers_path = v.clone();
                Ok(())
            }
            _ => return usage(),
        };
        if let Err(e) = r {
            eprintln!("g2g-llm-router: {e}");
            return usage();
        }
    }
    let Some(g2gd_uid) = g2gd_uid else {
        return usage();
    };
    if workers.is_empty() {
        return usage();
    }
    // SAFETY: ignoring SIGPIPE; sends use MSG_NOSIGNAL anyway.
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_IGN) };
    let (ssock, wsock) = match (
        stream::listen(&sessions_path, 0o660),
        open_seqpacket(&workers_path),
    ) {
        (Ok(a), Ok(b)) => (a, b),
        (Err(e), _) | (_, Err(e)) => {
            eprintln!("g2g-llm-router: {e}");
            return 1;
        }
    };
    let mut r = Router {
        workers,
        sessions: Vec::new(),
        conns: Vec::new(),
        next_id: 1,
        g2gd_uid,
        scratch: vec![0; 64 * 1024],
        wbuf: Vec::with_capacity(WIRE_MAX),
    };
    r.log(
        None,
        &format!(
            "serving {} VM(s); sessions from g2gd at {sessions_path}, workers at {workers_path}",
            r.workers.len()
        ),
    );

    loop {
        let mut progress = false;
        while r.sessions.len() < MAX_SESSIONS {
            let Some((fd, cred)) = stream::accept(ssock) else {
                break;
            };
            if cred.uid != r.g2gd_uid {
                r.log(
                    None,
                    &format!(
                        "refused a session connection from uid {}: not g2gd",
                        cred.uid
                    ),
                );
                close_fd(fd);
                continue;
            }
            let id = r.next_id;
            r.next_id += 1;
            r.sessions.push(Session {
                id,
                s: Stream::new(fd),
                vm: String::new(),
                w: None,
                slot: 0,
                state: State::Hello,
                since: Instant::now(),
                start_pending: false,
                abort_pending: false,
                done: false,
                input: Vec::new(),
                in_off: 0,
            });
            progress = true;
        }
        for i in 0..r.sessions.len() {
            if !r.sessions[i].done {
                progress |= r.step(i);
            }
        }
        r.sessions.retain(|s| !s.done);

        let mut pfd = vec![
            libc::pollfd {
                fd: ssock,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: wsock,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        for c in &r.conns {
            pfd.push(libc::pollfd {
                fd: c.fd,
                events: libc::POLLIN,
                revents: 0,
            });
        }
        let mut pw = Vec::new();
        for (wi, w) in r.workers.iter().enumerate() {
            let Some(fd) = w.fd else { continue };
            pfd.push(libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            });
            pw.push(wi);
        }
        for s in &r.sessions {
            pfd.push(libc::pollfd {
                fd: s.s.fd,
                events: s.s.events(IN_CAP),
                revents: 0,
            });
        }
        // SAFETY: pfd is a valid array of pollfd.
        let n = unsafe {
            libc::poll(
                pfd.as_mut_ptr(),
                pfd.len() as libc::nfds_t,
                if progress { 0 } else { 50 },
            )
        };
        if n <= 0 {
            continue;
        }
        let nconns = r.conns.len();
        for (k, &wi) in pw.iter().enumerate() {
            if pfd[2 + nconns + k].revents != 0 {
                r.handle_worker(wi);
            }
        }
        for ci in (0..nconns).rev() {
            if pfd[2 + ci].revents != 0 {
                r.handle_hello(ci);
            } else if r.conns[ci].since.elapsed() > HELLO {
                close_fd(r.conns[ci].fd);
                r.conns.swap_remove(ci);
            }
        }
        if pfd[1].revents & libc::POLLIN != 0 {
            // SAFETY: accept on our listening socket.
            let fd = unsafe {
                libc::accept4(
                    wsock,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    libc::SOCK_CLOEXEC,
                )
            };
            if fd >= 0 && r.conns.len() < MAX_CONNS {
                r.conns.push(Conn {
                    fd,
                    since: Instant::now(),
                });
            } else if fd >= 0 {
                close_fd(fd);
            }
        }
    }
}

/// For the C mock tests.
///
/// # Safety
/// `argv` must hold `argc` valid C strings.
#[cfg(feature = "mock")]
#[no_mangle]
pub unsafe extern "C" fn llm_router_main(argc: c_int, argv: *const *const libc::c_char) -> c_int {
    let args: Vec<String> = (0..argc as usize)
        .map(|i| CStr::from_ptr(*argv.add(i)).to_string_lossy().into_owned())
        .collect();
    run(&args)
}
