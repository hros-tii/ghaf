// SPDX-FileCopyrightText: 2022-2026 TII (SSRC) and the Ghaf contributors
// SPDX-License-Identifier: Apache-2.0

//! g2g-llm-listener: the g2g side of the GPU VM's LLM. It owns /dev/pkvm-g2g
//! (the pKVM mailbox is one per VM, so only one process may), accepts g2g-llm
//! channels from many client VMs at once, and hands each VM's sessions to that
//! VM's own worker process (g2g-llm-worker) over a unix socket.
//!
//! ```text
//! g2g-llm-listener -w vm=user [-w vm=user ...] [-p peers] [-s socket]
//! ```
//!
//! `-w` names the client VMs that may ask, and the user each VM's worker must
//! run as: a worker is trusted for a VM only if the kernel says (SO_PEERCRED)
//! that it runs as that VM's user. Workers run in parallel, one session at a
//! time each; a VM's further sessions wait for its worker.
//!
//! The listener never touches the model or the GPU, and does not interpret
//! what it passes on: requests are checked by the worker. It does see every
//! session's bytes, so it is kept small.
//!
//! Between the listener and its workers (g2g-llm/wire.h): a SOCK_SEQPACKET
//! unix socket, every message starting with a type byte.
//!   worker -> listener: 'H' + VM name once; then per session the answer
//!                       records 'T' 'X' 'E' of g2g-llm/proto.h, 'E' last.
//!   listener -> worker: 'S' a session starts; 'D' + bytes from the client;
//!                       'A' the client is gone (the worker still ends with 'E').

use std::collections::VecDeque;
#[cfg(feature = "mock")]
use std::ffi::CStr;
use std::ffi::CString;
use std::os::raw::c_int;
use std::time::{Duration, Instant};

use crate::{strerror, ChanId, G2g, MAX_RECORD};

const WIRE_SOCKET: &str = "/run/g2g-llm/workers.sock";
const WIRE_MAX: usize = 64 * 1024; // largest message, type byte included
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
const MAX_PER_VM: usize = 4; // sessions one VM may have open or waiting
const MAX_CONNS: usize = 8; // worker connections that have not said hello
const HELLO: Duration = Duration::from_millis(5000);
const WORKER_WAIT: Duration = Duration::from_millis(120_000); // a worker can take a while to load its model
const DRAIN: Duration = Duration::from_millis(5000); // after 'E', for the client to close
const OUTQ: usize = 4;

/// struct llm_done of proto.h: status, n_prompt, n_gen, prompt_ms, gen_ms.
fn llm_done(status: i32) -> [u8; 20] {
    let mut d = [0u8; 20];
    d[..4].copy_from_slice(&status.to_ne_bytes());
    d
}

struct Worker {
    vm: String,
    uid: u32,
    fd: Option<c_int>, // None: not connected
    cur: Option<u64>,  // the session it is serving
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum State {
    Queued,  // waiting for its VM's worker
    Active,  // the worker is serving it
    Aborted, // the client is gone; waiting for the worker's 'E'
    Closing, // the worker is done; flushing, then waiting for the client to close
}

struct Session {
    id: u64,
    c: ChanId,
    w: Option<usize>,
    state: State,
    since: Instant,
    start_pending: bool,
    abort_pending: bool,
    draining: bool,
    done: bool,
    input: Vec<u8>, // one client record, being passed to the worker
    in_len: usize,
    in_off: usize,
    outq: VecDeque<Vec<u8>>, // records for the client
}

struct Conn {
    fd: c_int,
    since: Instant,
}

struct Listener {
    g: G2g,
    workers: Vec<Worker>,
    sessions: Vec<Session>,
    conns: Vec<Conn>,
    next_id: u64,
    wbuf: Vec<u8>,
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

impl Listener {
    fn log(&self, s: Option<&Session>, msg: &str) {
        match s {
            Some(s) => {
                let vm = match s.w {
                    Some(w) => self.workers[w].vm.as_str(),
                    None => self.g.chan_peer(s.c),
                };
                eprintln!("g2g-llm-listener: session {} ({vm}): {msg}", s.id);
            }
            None => eprintln!("g2g-llm-listener: {msg}"),
        }
    }

    fn find_worker(&self, vm: &str) -> Option<usize> {
        self.workers.iter().position(|w| w.vm == vm)
    }

    fn sess(&self, id: u64) -> Option<usize> {
        self.sessions.iter().position(|s| s.id == id && !s.done)
    }

    // --- session life -------------------------------------------------------

    fn to_closing(s: &mut Session) {
        s.input = Vec::new();
        s.state = State::Closing;
        s.draining = false;
    }

    fn push_out(s: &mut Session, typ: u8, data: &[u8]) {
        if s.outq.len() < OUTQ {
            let mut r = Vec::with_capacity(data.len() + 1);
            r.push(typ);
            r.extend_from_slice(data);
            s.outq.push_back(r);
        }
    }

    fn fail(&mut self, i: usize, status: i32, msg: &str) {
        self.log(Some(&self.sessions[i]), msg);
        let s = &mut self.sessions[i];
        s.outq.clear();
        Self::push_out(s, REC_ERROR, msg.as_bytes());
        Self::push_out(s, REC_END, &llm_done(status));
        Self::to_closing(s);
    }

    fn finish(&mut self, i: usize) {
        let s = &mut self.sessions[i];
        if let Some(w) = s.w {
            if self.workers[w].cur == Some(s.id) {
                self.workers[w].cur = None;
            }
        }
        s.done = true;
        s.outq.clear();
        s.input = Vec::new();
        let c = s.c;
        self.g.close(c);
    }

    /// Sends what it can without waiting. Err: the client is gone.
    fn flush_out(&mut self, i: usize) -> Result<bool, ()> {
        let mut progress = false;
        let s = &mut self.sessions[i];
        while let Some(r) = s.outq.front() {
            match self.g.send(s.c, r, 0) {
                Ok(()) => {
                    s.outq.pop_front();
                    progress = true;
                }
                Err(e) if e == -libc::ETIMEDOUT => break,
                Err(_) => return Err(()),
            }
        }
        Ok(progress)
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
        let Some(sid) = self.workers[w].cur.take() else {
            return;
        };
        let Some(i) = self.sess(sid) else { return };
        if self.sessions[i].state == State::Active {
            let vm = self.workers[w].vm.clone();
            self.fail(i, -libc::EIO, &format!("the worker for {vm} failed"));
        } else {
            Self::to_closing(&mut self.sessions[i]); // aborted: the client is gone anyway
        }
    }

    fn client_gone(&mut self, i: usize) {
        self.log(Some(&self.sessions[i]), "the client went away");
        let s = &mut self.sessions[i];
        s.outq.clear();
        if s.state == State::Active {
            s.state = State::Aborted;
            s.abort_pending = true;
        } else {
            Self::to_closing(s);
        }
    }

    fn new_session(&mut self, c: ChanId) {
        let id = self.next_id;
        self.next_id += 1;
        let w = self.find_worker(self.g.chan_peer(c));
        self.sessions.push(Session {
            id,
            c,
            w,
            state: State::Queued,
            since: Instant::now(),
            start_pending: false,
            abort_pending: false,
            draining: false,
            done: false,
            input: Vec::new(),
            in_len: 0,
            in_off: 0,
            outq: VecDeque::new(),
        });
        let i = self.sessions.len() - 1;
        let Some(w) = w else {
            let peer = self.g.chan_peer(c).to_owned();
            self.fail(
                i,
                -libc::EACCES,
                &format!("{peer} has no worker on this VM"),
            );
            return;
        };
        let n = self
            .sessions
            .iter()
            .filter(|s| !s.done && s.w == Some(w) && s.state != State::Closing)
            .count();
        if n > MAX_PER_VM {
            let vm = self.workers[w].vm.clone();
            self.fail(i, -libc::EBUSY, &format!("too many requests from {vm}"));
            return;
        }
        self.log(Some(&self.sessions[i]), "new");
    }

    /// One step of a session, without waiting. True if anything moved.
    fn step(&mut self, i: usize) -> bool {
        let mut progress = false;
        if self.sessions[i].state == State::Queued {
            let w = self.sessions[i].w.expect("queued sessions have a worker");
            if self.workers[w].fd.is_some() && self.workers[w].cur.is_none() {
                let s = &mut self.sessions[i];
                s.input = vec![0; MAX_RECORD];
                s.in_len = 0;
                s.in_off = 0;
                s.state = State::Active;
                s.start_pending = true;
                self.workers[w].cur = Some(s.id);
                progress = true;
            } else if self.sessions[i].since.elapsed() > WORKER_WAIT {
                let vm = self.workers[w].vm.clone();
                self.fail(
                    i,
                    -libc::EAGAIN,
                    &format!("no worker for {vm} is available"),
                );
                return true;
            } else {
                return false;
            }
        }
        match self.sessions[i].state {
            State::Queued => progress,
            State::Active => self.step_active(i) || progress,
            State::Aborted => {
                if !self.sessions[i].abort_pending {
                    return false;
                }
                let w = self.sessions[i].w.unwrap();
                let fd = self.workers[w].fd.unwrap();
                match wsend(fd, &[W_ABORT]) {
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
            State::Closing => self.step_closing(i),
        }
    }

    fn step_active(&mut self, i: usize) -> bool {
        let mut progress = false;
        let w = self.sessions[i].w.unwrap();
        let Some(fd) = self.workers[w].fd else {
            return false;
        };
        if self.sessions[i].start_pending {
            match wsend(fd, &[W_START]) {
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
        // client -> worker
        let s = &mut self.sessions[i];
        if s.in_off == s.in_len {
            match self.g.recv(s.c, &mut s.input, 0) {
                Ok(n) => {
                    s.in_len = n;
                    s.in_off = 0;
                    progress = true;
                }
                Err(e) if e == -libc::ETIMEDOUT => {}
                Err(_) => {
                    self.client_gone(i);
                    return true;
                }
            }
        }
        let s = &mut self.sessions[i];
        while s.in_off < s.in_len {
            let k = (s.in_len - s.in_off).min(WIRE_MAX - 1);
            self.wbuf.clear();
            self.wbuf.push(W_DATA);
            self.wbuf
                .extend_from_slice(&s.input[s.in_off..s.in_off + k]);
            match wsend(fd, &self.wbuf) {
                Ok(()) => {
                    s.in_off += k;
                    progress = true;
                }
                Err(libc::EAGAIN) => break,
                Err(e) => {
                    self.worker_down(w, &strerror(-e));
                    return true;
                }
            }
        }
        // worker -> client: what handle_worker() queued
        match self.flush_out(i) {
            Ok(p) => progress || p,
            Err(()) => {
                self.client_gone(i);
                true
            }
        }
    }

    fn step_closing(&mut self, i: usize) -> bool {
        let progress = match self.flush_out(i) {
            Ok(p) => p,
            Err(()) => {
                self.finish(i);
                return true;
            }
        };
        let s = &mut self.sessions[i];
        if !s.outq.is_empty() {
            return progress;
        }
        if !s.draining {
            // Let the client read everything and close first.
            s.draining = true;
            s.since = Instant::now();
        }
        let mut scratch = [0u8; 256];
        let r = self.g.recv(s.c, &mut scratch, 0);
        let gone = matches!(r, Err(e) if e != -libc::ETIMEDOUT && e != -libc::EMSGSIZE);
        if gone || s.since.elapsed() > DRAIN {
            self.finish(i);
            return true;
        }
        progress
    }

    // --- workers -------------------------------------------------------------

    fn handle_worker(&mut self, w: usize) {
        let Some(fd) = self.workers[w].fd else { return };
        let mut buf = std::mem::take(&mut self.wbuf);
        buf.resize(WIRE_MAX, 0);
        let r = wrecv(fd, &mut buf);
        let n = match r {
            Ok(None) => {
                self.wbuf = buf;
                return;
            }
            Ok(Some(0)) => {
                self.wbuf = buf;
                self.worker_down(w, "disconnected");
                return;
            }
            Ok(Some(n)) => n,
            Err(e) => {
                self.wbuf = buf;
                self.worker_down(w, &strerror(-e));
                return;
            }
        };
        let typ = buf[0];
        let si = self.workers[w].cur.and_then(|id| self.sess(id));
        let Some(i) = si else {
            self.wbuf = buf;
            self.worker_down(w, "sent a record outside a session");
            return;
        };
        if typ != REC_TEXT && typ != REC_ERROR && typ != REC_END {
            self.wbuf = buf;
            self.worker_down(w, "sent a record of an unknown type");
            return;
        }
        let s = &mut self.sessions[i];
        if s.state == State::Active {
            Self::push_out(s, typ, &buf[1..n]);
        }
        if typ == REC_END {
            self.workers[w].cur = None;
            Self::to_closing(&mut self.sessions[i]);
        }
        self.wbuf = buf;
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
        if n < 2 || buf[0] != W_HELLO || n > 64 {
            self.log(None, "a worker connection without a hello: dropped");
            close_fd(fd);
            return;
        }
        let name = String::from_utf8_lossy(&buf[1..n]).into_owned();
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
        self.log(
            None,
            &format!("worker for {name} connected (pid {})", cred.pid),
        );
    }
}

// --- main ---------------------------------------------------------------------

fn parse_worker(arg: &str, workers: &mut Vec<Worker>) -> Result<(), String> {
    let (vm, user) = arg.split_once('=').ok_or("-w wants vm=user")?;
    if vm.is_empty()
        || vm.len() >= 64
        || workers.len() == MAX_WORKERS
        || workers.iter().any(|w| w.vm == vm)
    {
        return Err(format!("bad -w {arg}"));
    }
    let uid = if user.starts_with(|c: char| c.is_ascii_digit()) {
        user.parse().map_err(|_| format!("bad uid {user}"))?
    } else {
        let cu = CString::new(user).map_err(|_| "bad user name")?;
        // SAFETY: getpwnam with a valid C string; read before any other call.
        let pw = unsafe { libc::getpwnam(cu.as_ptr()) };
        if pw.is_null() {
            return Err(format!("no user {user}"));
        }
        unsafe { (*pw).pw_uid }
    };
    workers.push(Worker {
        vm: vm.to_owned(),
        uid,
        fd: None,
        cur: None,
    });
    Ok(())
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
    eprintln!("usage: g2g-llm-listener -w vm=user [-w vm=user ...] [-p peers] [-s socket]");
    2
}

/// The listener's main: never returns unless setup fails.
pub fn run(args: &[String]) -> i32 {
    let mut workers = Vec::new();
    let mut peers: Option<String> = None;
    let mut path = WIRE_SOCKET.to_owned();
    let mut it = args.iter().skip(1);
    while let Some(a) = it.next() {
        let Some(v) = it.next() else { return usage() };
        match a.as_str() {
            "-w" => {
                if let Err(e) = parse_worker(v, &mut workers) {
                    eprintln!("g2g-llm-listener: {e}");
                    return usage();
                }
            }
            "-p" => peers = Some(v.clone()),
            "-s" => path = v.clone(),
            _ => return usage(),
        }
    }
    if workers.is_empty() {
        return usage();
    }
    // SAFETY: ignoring SIGPIPE; sends use MSG_NOSIGNAL anyway.
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_IGN) };
    let lsock = match open_socket(&path) {
        Ok(fd) => fd,
        Err(e) => {
            eprintln!("g2g-llm-listener: {e}");
            return 1;
        }
    };
    let g = match G2g::open(peers.as_deref()) {
        Ok(g) => g,
        Err(e) => {
            eprintln!("g2g-llm-listener: g2g: {}", strerror(e));
            return 1;
        }
    };
    let mut l = Listener {
        g,
        workers,
        sessions: Vec::new(),
        conns: Vec::new(),
        next_id: 1,
        wbuf: Vec::with_capacity(WIRE_MAX),
    };
    l.log(
        None,
        &format!(
            "waiting for requests from {} VM(s); workers connect at {path}",
            l.workers.len()
        ),
    );

    loop {
        let mut progress = false;
        while l.sessions.len() < MAX_SESSIONS {
            match l.g.listen(0) {
                Ok(c) => {
                    l.new_session(c);
                    progress = true;
                }
                Err(_) => break,
            }
        }
        for i in 0..l.sessions.len() {
            if !l.sessions[i].done {
                progress |= l.step(i);
            }
        }
        l.sessions.retain(|s| !s.done);

        let mut pfd = vec![libc::pollfd {
            fd: lsock,
            events: libc::POLLIN,
            revents: 0,
        }];
        for c in &l.conns {
            pfd.push(libc::pollfd {
                fd: c.fd,
                events: libc::POLLIN,
                revents: 0,
            });
        }
        let mut pw = Vec::new();
        for (wi, w) in l.workers.iter().enumerate() {
            let Some(fd) = w.fd else { continue };
            // Read the next record only when the last one has gone to the client.
            let busy = w
                .cur
                .and_then(|id| l.sessions.iter().find(|s| s.id == id))
                .is_some_and(|s| s.state == State::Active && !s.outq.is_empty());
            pfd.push(libc::pollfd {
                fd,
                events: if busy { 0 } else { libc::POLLIN },
                revents: 0,
            });
            pw.push(wi);
        }
        // SAFETY: pfd is a valid array of pollfd.
        let n = unsafe {
            libc::poll(
                pfd.as_mut_ptr(),
                pfd.len() as libc::nfds_t,
                if progress { 0 } else { 1 },
            )
        };
        if n <= 0 {
            continue;
        }
        let nconns = l.conns.len();
        for (k, &wi) in pw.iter().enumerate() {
            if pfd[1 + nconns + k].revents != 0 {
                l.handle_worker(wi);
            }
        }
        for ci in (0..nconns).rev() {
            if pfd[1 + ci].revents != 0 {
                l.handle_hello(ci);
            } else if l.conns[ci].since.elapsed() > HELLO {
                close_fd(l.conns[ci].fd);
                l.conns.swap_remove(ci);
            }
        }
        if pfd[0].revents & libc::POLLIN != 0 {
            // SAFETY: accept on our listening socket.
            let fd = unsafe {
                libc::accept4(
                    lsock,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    libc::SOCK_CLOEXEC,
                )
            };
            if fd >= 0 && l.conns.len() < MAX_CONNS {
                l.conns.push(Conn {
                    fd,
                    since: Instant::now(),
                });
            } else if fd >= 0 {
                close_fd(fd);
            }
        }
    }
}

/// For the C mock tests: the same entry point name as listener.c had.
///
/// # Safety
/// `argv` must hold `argc` valid C strings.
#[cfg(feature = "mock")]
#[no_mangle]
pub unsafe extern "C" fn llm_listener_main(argc: c_int, argv: *const *const libc::c_char) -> c_int {
    let args: Vec<String> = (0..argc as usize)
        // SAFETY: argv holds argc valid C strings.
        .map(|i| {
            unsafe { CStr::from_ptr(*argv.add(i)) }
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    run(&args)
}
