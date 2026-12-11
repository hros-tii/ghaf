// SPDX-FileCopyrightText: 2022-2026 TII (SSRC) and the Ghaf contributors
// SPDX-License-Identifier: Apache-2.0

//! g2g: guest-to-guest channels between protected pKVM VMs, for one process
//! per VM. A Rust port of libg2g, wire-compatible with it: a Rust side talks
//! to a C side.
//!
//! A VM's identity is the one pvmfw registers for it: the first 128 bits of
//! SHA-256("pkvm-g2g-id:" || authority hash || VM name), where the authority
//! hash (SHA-512 of the AVB key that signed the VM) is read from this VM's own
//! DICE certificate in /dev/open-dice0. Peers are named, and only the VMs in
//! the peers file (the whitelist) are ever talked to.
//!
//! A channel is one shared region the client offers to the server: a header
//! page and two byte rings, client->server and server->client, carrying
//! length-prefixed records. The pKVM mailbox only sets channels up and tears
//! them down. Both sides poll the rings.
//!
//! The peer can write the shared region at any time. Every record is copied
//! out before it is used, and every index the peer writes is bounds-checked;
//! a violation closes the channel. Callers must treat received data as
//! untrusted input too.
//!
//! The pKVM mailbox is per VM, so only one process per VM may use g2g, from
//! one thread: [`G2g`] is neither Send nor Sync.
//!
//! Errors are negative errno values (`-libc::ETIMEDOUT`, `-libc::EPIPE`, ...),
//! as in libg2g.

pub mod dice;
pub mod g2gd;
pub mod llm_router;
pub mod ring;
pub mod stream;
pub mod sys;

use std::collections::VecDeque;
use std::ffi::CString;
use std::os::raw::c_int;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use ring::{guarded, Ring, REC_HDR};
use sha2::{Digest, Sha256};
use sys::{Accept, End, Ident, Msg, Offer, PAGE};

pub use sys::Ident as PeerIdent;

pub const PEERS_DEFAULT: &str = "/run/g2g/peers";
/// The largest record a channel carries.
pub const MAX_RECORD: usize = 1 << 20;

const MAX_PEERS: usize = 16;
const NAME_MAX_LEN: usize = 64;
const MAX_PENDING: usize = 8;
const LIVENESS: Duration = Duration::from_millis(200); // how often a wait checks the peer is alive
const CLOSE_ACK_MS: i32 = 1000; // how long an owner waits for the borrower to let go

// Mailbox messages: payload[0] is the kind, then two arguments.
const fn g2g_msg(t: u64) -> u64 {
    0x6732676300000000 | t // "g2gc"
}
const MSG_OPEN: u64 = g2g_msg(1); // client -> server: handle, nr_pages
const MSG_READY: u64 = g2g_msg(2); // server -> client: handle
const MSG_CLOSE: u64 = g2g_msg(3); // either way: handle
const MSG_CLOSE_ACK: u64 = g2g_msg(4); // server -> client: handle

const CHAN_MAGIC: u64 = 0x314e414843673267; // "g2gCHAN1"
const CHAN_VERSION: u64 = 1;

// Page 0 of a channel's shared region (struct chan_hdr in libg2g); the two
// rings follow it. Each ring control word sits on its own 64-byte line.
const H_MAGIC: usize = 0;
const H_VERSION: usize = 8;
const H_NR_PAGES: usize = 16;
const H_RING_SIZE: usize = 24;
const H_C2S_HEAD: usize = 64;
const H_C2S_TAIL: usize = 128;
const H_S2C_HEAD: usize = 192;
const H_S2C_TAIL: usize = 256;

pub fn strerror(e: i32) -> String {
    std::io::Error::from_raw_os_error(-e).to_string()
}

/// The identity pvmfw registers for a VM named `name` and signed with `auth`.
pub fn name_to_ident(auth: &[u8; 64], name: &str) -> Ident {
    let mut buf = Vec::with_capacity(12 + 64 + name.len());
    buf.extend_from_slice(b"pkvm-g2g-id:");
    buf.extend_from_slice(auth);
    buf.extend_from_slice(name.as_bytes());
    let d = Sha256::digest(&buf);
    Ident {
        id_lo: u64::from_le_bytes(d[..8].try_into().unwrap()),
        id_hi: u64::from_le_bytes(d[8..16].try_into().unwrap()),
        incarnation: 0,
    }
}

struct Peer {
    name: String,
    id: Ident, // incarnation unused
}

struct Pending {
    peer: usize,
    from: Ident,
    handle: u64,
    nr_pages: u64,
}

/// A channel, as the caller holds it. Valid until [`G2g::close`].
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct ChanId(u64);

struct Chan {
    id: ChanId,
    peer: usize,
    remote: Ident, // with the incarnation the channel is bound to
    client: bool,  // this side offered the pages
    handle: u64,
    nr_pages: u64,
    base: *mut u8, // the mapping; null once unmapped
    tx: Ring,
    rx: Ring,
    ready: bool,
    acked: bool,
    dead: bool, // closed, failed or peer gone
    checked: Instant,
}

impl Chan {
    fn len(&self) -> usize {
        self.nr_pages as usize * PAGE
    }
}

struct Waiter {
    start: Instant,
    timeout_ms: i32,
    spins: u32,
    sleep_us: u64,
}

impl Waiter {
    fn new(timeout_ms: i32) -> Waiter {
        Waiter {
            start: Instant::now(),
            timeout_ms,
            spins: 0,
            sleep_us: 10,
        }
    }

    /// Backs off a little more each call: spin, then sleep up to 1 ms.
    fn step(&mut self) -> Result<(), i32> {
        if self.timeout_ms >= 0
            && self.start.elapsed() >= Duration::from_millis(self.timeout_ms as u64)
        {
            return Err(-libc::ETIMEDOUT);
        }
        if self.spins < 1000 {
            self.spins += 1;
            return Ok(());
        }
        std::thread::sleep(Duration::from_micros(self.sleep_us));
        if self.sleep_us < 1000 {
            self.sleep_us *= 2;
        }
        Ok(())
    }
}

fn ring_size_for(nr_pages: u64) -> u64 {
    ((nr_pages - 1) * PAGE as u64 / 2) & !7
}

/// This VM's end of g2g: the device, its identity, the whitelist, and the
/// channels it holds.
pub struct G2g {
    fd: c_int,
    me: Ident,
    auth: [u8; 64],
    peers: Vec<Peer>,
    pending: VecDeque<Pending>,
    chans: Vec<Chan>,
    next_id: u64,
}

fn load_peers(path: &str, auth: &[u8; 64]) -> Result<Vec<Peer>, i32> {
    let text = std::fs::read_to_string(path).map_err(|e| -e.raw_os_error().unwrap_or(libc::EIO))?;
    let mut peers = Vec::new();
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or("");
        let name = line.trim_matches(|c| c == ' ' || c == '\t' || c == '\r');
        if name.is_empty() {
            continue;
        }
        if peers.len() == MAX_PEERS || name.len() >= NAME_MAX_LEN {
            return Err(-libc::E2BIG);
        }
        peers.push(Peer {
            name: name.to_owned(),
            id: name_to_ident(auth, name),
        });
    }
    Ok(peers)
}

impl G2g {
    /// Opens /dev/pkvm-g2g, reads the authority hash and loads the peers file.
    pub fn open(peers_path: Option<&str>) -> Result<G2g, i32> {
        ring::install_guard();
        let auth = dice::read_authority_hash().map_err(|e| {
            eprintln!("{e}");
            -libc::ENODEV
        })?;
        let peers = load_peers(peers_path.unwrap_or(PEERS_DEFAULT), &auth)?;
        let dev = CString::new("/dev/pkvm-g2g").unwrap();
        let fd = sys::open(&dev, libc::O_RDWR | libc::O_CLOEXEC)?;
        let mut me = Ident::default();
        // SAFETY: SELF fills an Ident.
        if let Err(e) = unsafe { sys::ioctl(fd, sys::IOC_SELF, &mut me) } {
            sys::close(fd);
            return Err(e);
        }
        if me.id_lo == 0 && me.id_hi == 0 {
            sys::close(fd);
            return Err(-libc::EPERM); // not booted through pvmfw
        }
        Ok(G2g {
            fd,
            me,
            auth,
            peers,
            pending: VecDeque::new(),
            chans: Vec::new(),
            next_id: 1,
        })
    }

    /// This VM's identity.
    pub fn self_ident(&self) -> Ident {
        self.me
    }

    /// The authority hash from DICE.
    pub fn auth_hash(&self) -> &[u8; 64] {
        &self.auth
    }

    fn find_peer_name(&self, name: &str) -> Option<usize> {
        self.peers.iter().position(|p| p.name == name)
    }

    fn find_peer_id(&self, id: &Ident) -> Option<usize> {
        self.peers
            .iter()
            .position(|p| p.id.id_lo == id.id_lo && p.id.id_hi == id.id_hi)
    }

    /// The peer's live identity; incarnation 0 if it is not running.
    fn lookup(&self, peer: usize) -> Result<Ident, i32> {
        let mut id = self.peers[peer].id;
        id.incarnation = 0;
        // SAFETY: LOOKUP takes and fills an Ident.
        unsafe { sys::ioctl(self.fd, sys::IOC_LOOKUP, &mut id) }?;
        Ok(id)
    }

    /// The identity of a listed peer, with its live incarnation (0 if not running).
    pub fn peer(&self, name: &str) -> Result<Ident, i32> {
        self.lookup(self.find_peer_name(name).ok_or(-libc::ENOENT)?)
    }

    fn idx(&self, c: ChanId) -> usize {
        self.chans
            .iter()
            .position(|x| x.id == c)
            .expect("a ChanId used after close")
    }

    // --- mailbox -------------------------------------------------------------

    /// Sends a control message, draining our own mailbox while the peer's is full.
    fn send_ctl(
        &mut self,
        to: Ident,
        kind: u64,
        a: u64,
        b: u64,
        timeout_ms: i32,
    ) -> Result<(), i32> {
        let mut m = Msg {
            peer: to,
            flags: 0,
            payload: [kind, a, b, 0],
        };
        let mut w = Waiter::new(timeout_ms);
        loop {
            // SAFETY: MSG_SEND reads a Msg.
            match unsafe { sys::ioctl(self.fd, sys::IOC_MSG_SEND, &mut m) } {
                Ok(()) => return Ok(()),
                Err(e) if e != -libc::EAGAIN => return Err(e),
                Err(_) => {}
            }
            self.pump();
            w.step()?;
        }
    }

    fn chan_unmap(&mut self, i: usize) {
        let c = &mut self.chans[i];
        if c.base.is_null() {
            return;
        }
        sys::munmap(c.base, c.len());
        c.base = std::ptr::null_mut();
        let (client, handle) = (c.client, c.handle);
        let mut e = End { handle, flags: 0 };
        let req = if client {
            sys::IOC_REVOKE
        } else {
            sys::IOC_RELEASE
        };
        // SAFETY: REVOKE and RELEASE read an End.
        if let Err(err) = unsafe { sys::ioctl(self.fd, req, &mut e) } {
            if !(err == -libc::ENOENT && !client) {
                // RELEASE's ENOENT: the owner already ended it.
                eprintln!(
                    "g2g: {} of handle {:#x}: {}",
                    if client { "REVOKE" } else { "RELEASE" },
                    handle,
                    strerror(err)
                );
            }
        }
    }

    fn find_chan(&self, peer: usize, handle: u64) -> Option<usize> {
        self.chans
            .iter()
            .position(|c| c.peer == peer && c.handle == handle && !c.dead)
    }

    /// Handles every waiting mailbox message; drops anything not from a listed peer.
    fn pump(&mut self) {
        loop {
            let mut m = Msg::default(); // flags must be 0
                                        // SAFETY: MSG_RECV fills a Msg.
            if unsafe { sys::ioctl(self.fd, sys::IOC_MSG_RECV, &mut m) }.is_err() {
                return;
            }
            let Some(peer) = self.find_peer_id(&m.peer) else {
                continue;
            };
            match m.payload[0] {
                MSG_OPEN => {
                    if self.pending.len() < MAX_PENDING {
                        self.pending.push_back(Pending {
                            peer,
                            from: m.peer,
                            handle: m.payload[1],
                            nr_pages: m.payload[2],
                        });
                    }
                }
                MSG_READY => {
                    if let Some(i) = self.find_chan(peer, m.payload[1]) {
                        let c = &mut self.chans[i];
                        if c.client && c.remote.incarnation == m.peer.incarnation {
                            c.ready = true;
                        }
                    }
                }
                MSG_CLOSE => {
                    // Single-threaded: nothing is reading the region right now.
                    if let Some(i) = self.find_chan(peer, m.payload[1]) {
                        self.chans[i].dead = true;
                        self.chan_unmap(i);
                        if !self.chans[i].client {
                            let (remote, handle) = (self.chans[i].remote, self.chans[i].handle);
                            let _ = self.send_ctl(remote, MSG_CLOSE_ACK, handle, 0, 100);
                        }
                    }
                }
                MSG_CLOSE_ACK => {
                    for c in self.chans.iter_mut() {
                        if c.peer == peer && c.handle == m.payload[1] && c.client {
                            c.acked = true;
                        }
                    }
                }
                _ => {}
            }
        }
    }

    /// Between ring polls: handle the mailbox, and notice a peer that went away.
    fn chan_check(&mut self, i: usize) -> Result<(), i32> {
        self.pump();
        let c = &self.chans[i];
        if !c.dead && c.checked.elapsed() >= LIVENESS {
            self.chans[i].checked = Instant::now();
            if let Ok(now) = self.lookup(self.chans[i].peer) {
                if now.incarnation != self.chans[i].remote.incarnation {
                    self.chans[i].dead = true;
                    self.chan_unmap(i);
                }
            }
        }
        if self.chans[i].dead {
            Err(-libc::EPIPE)
        } else {
            Ok(())
        }
    }

    // --- channels ------------------------------------------------------------

    fn chan_setup_rings(c: &mut Chan) {
        let size = ring_size_for(c.nr_pages);
        // SAFETY: offsets inside the mapping of nr_pages >= 2 pages.
        unsafe {
            let b = c.base;
            let rings = b.add(PAGE);
            let c2s = Ring {
                head: b.add(H_C2S_HEAD),
                tail: b.add(H_C2S_TAIL),
                data: rings,
                size,
                pos: 0,
            };
            let s2c = Ring {
                head: b.add(H_S2C_HEAD),
                tail: b.add(H_S2C_TAIL),
                data: rings.add(size as usize),
                size,
                pos: 0,
            };
            if c.client {
                (c.tx, c.rx) = (c2s, s2c);
            } else {
                (c.tx, c.rx) = (s2c, c2s);
            }
        }
    }

    /// Ends a live channel: tells the peer, and as the owner waits (briefly)
    /// for the borrower to unmap before taking the pages back, since a
    /// borrower touching a revoked page gets SIGBUS.
    fn chan_shutdown(&mut self, i: usize, tell_peer: bool) {
        if self.chans[i].dead {
            return;
        }
        self.chans[i].dead = true;
        let (remote, handle, client) = (
            self.chans[i].remote,
            self.chans[i].handle,
            self.chans[i].client,
        );
        if tell_peer && self.send_ctl(remote, MSG_CLOSE, handle, 0, 100).is_ok() && client {
            let mut w = Waiter::new(CLOSE_ACK_MS);
            while !self.chans[i].acked && w.step().is_ok() {
                self.pump();
            }
        }
        self.chan_unmap(i);
    }

    fn chan_new(
        &mut self,
        peer: usize,
        remote: Ident,
        client: bool,
        handle: u64,
        nr_pages: u64,
    ) -> usize {
        let id = ChanId(self.next_id);
        self.next_id += 1;
        self.chans.push(Chan {
            id,
            peer,
            remote,
            client,
            handle,
            nr_pages,
            base: std::ptr::null_mut(),
            tx: Ring::empty(),
            rx: Ring::empty(),
            ready: false,
            acked: false,
            dead: false,
            checked: Instant::now(),
        });
        self.chans.len() - 1
    }

    /// Client: offers the listed peer `name` a channel of `nr_pages` pages
    /// (2..512) and waits for it to be accepted. timeout_ms < 0 waits forever.
    pub fn connect(&mut self, name: &str, nr_pages: u32, timeout_ms: i32) -> Result<ChanId, i32> {
        let c = self.connect_begin(name, nr_pages)?;
        let mut w = Waiter::new(timeout_ms);
        loop {
            let r = match self.connect_poll(c) {
                Ok(true) => return Ok(c),
                Ok(false) => w.step(),
                Err(e) => Err(e),
            };
            if let Err(e) = r {
                self.close(c); // the server may have mapped it already
                return Err(e);
            }
        }
    }

    /// Client, without waiting: offers the channel and sends OPEN. Then call
    /// [`G2g::connect_poll`] until it is accepted, or [`G2g::close`] to give up.
    pub fn connect_begin(&mut self, name: &str, nr_pages: u32) -> Result<ChanId, i32> {
        let peer = self.find_peer_name(name).ok_or(-libc::ENOENT)?;
        if !(2..=sys::MAX_PAGES).contains(&(nr_pages as u64)) {
            return Err(-libc::EINVAL);
        }
        let remote = self.lookup(peer)?;
        if remote.incarnation == 0 {
            return Err(-libc::ESRCH);
        }
        let mut o = Offer {
            peer: remote,
            nr_pages: nr_pages as u64,
            ..Default::default()
        };
        // SAFETY: OFFER takes and fills an Offer.
        unsafe { sys::ioctl(self.fd, sys::IOC_OFFER, &mut o) }?;
        let i = self.chan_new(peer, remote, true, o.handle, nr_pages as u64);
        let id = self.chans[i].id;
        if let Err(e) = self.connect_mapped(i, o.mmap_offset) {
            let i = self.idx(id);
            self.chan_shutdown(i, false);
            self.chans.remove(i);
            return Err(e);
        }
        Ok(id)
    }

    /// Client: Ok(true) once the server has accepted, Ok(false) not yet.
    /// An error means the channel failed; [`G2g::close`] it.
    pub fn connect_poll(&mut self, c: ChanId) -> Result<bool, i32> {
        let i = self.idx(c);
        if self.chans[i].ready {
            return Ok(true);
        }
        self.chan_check(i)?;
        Ok(self.chans[i].ready)
    }

    fn connect_mapped(&mut self, i: usize, off: u64) -> Result<(), i32> {
        let len = self.chans[i].len();
        let base = sys::mmap_shared(len, libc::PROT_READ | libc::PROT_WRITE, self.fd, off)?;
        let c = &mut self.chans[i];
        c.base = base;
        let nr = c.nr_pages;
        // The pages come zeroed. They are this VM's own, so they cannot be
        // revoked under us; guarded all the same.
        let wrote = guarded(base, len, || unsafe {
            ring::store(base.add(H_MAGIC), CHAN_MAGIC, Ordering::Relaxed);
            ring::store(base.add(H_VERSION), CHAN_VERSION, Ordering::Relaxed);
            ring::store(base.add(H_NR_PAGES), nr, Ordering::Relaxed);
            ring::store(base.add(H_RING_SIZE), ring_size_for(nr), Ordering::Release);
        });
        if wrote.is_err() {
            return Err(-libc::EPIPE);
        }
        Self::chan_setup_rings(c);
        let (remote, handle) = (c.remote, c.handle);
        self.send_ctl(remote, MSG_OPEN, handle, nr, 1000)
    }

    /// Maps an offered channel and checks its header against what we expect.
    fn chan_accept(&mut self, p: &Pending) -> Result<ChanId, i32> {
        if !(2..=sys::MAX_PAGES).contains(&p.nr_pages) {
            return Err(-libc::EPROTO);
        }
        let mut a = Accept {
            owner: p.from,
            handle: p.handle,
            nr_pages: p.nr_pages,
            ..Default::default()
        };
        // SAFETY: ACCEPT takes and fills an Accept.
        unsafe { sys::ioctl(self.fd, sys::IOC_ACCEPT, &mut a) }?;
        let i = self.chan_new(p.peer, p.from, false, p.handle, p.nr_pages);
        let id = self.chans[i].id;
        let len = self.chans[i].len();
        let res = (|| {
            let base = sys::mmap_shared(
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                self.fd,
                a.mmap_offset,
            )?;
            self.chans[i].base = base;
            let nr = p.nr_pages;
            let ok = guarded(base, len, || unsafe {
                ring::load(base.add(H_RING_SIZE), Ordering::Acquire) == ring_size_for(nr)
                    && ring::load(base.add(H_MAGIC), Ordering::Relaxed) == CHAN_MAGIC
                    && ring::load(base.add(H_VERSION), Ordering::Relaxed) == CHAN_VERSION
                    && ring::load(base.add(H_NR_PAGES), Ordering::Relaxed) == nr
            });
            if ok != Ok(true) {
                return Err(-libc::EPROTO);
            }
            Self::chan_setup_rings(&mut self.chans[i]); // sizes from nr_pages, not from the header
            let (remote, handle) = (self.chans[i].remote, self.chans[i].handle);
            self.send_ctl(remote, MSG_READY, handle, 0, 1000)
        })();
        match res {
            Ok(()) => Ok(id),
            Err(e) => {
                let i = self.idx(id);
                self.chan_unmap(i);
                self.chans.remove(i);
                Err(e)
            }
        }
    }

    /// Server: waits for a channel from any listed peer and accepts it.
    /// timeout_ms 0 only looks; < 0 waits forever.
    pub fn listen(&mut self, timeout_ms: i32) -> Result<ChanId, i32> {
        let mut w = Waiter::new(timeout_ms);
        loop {
            self.pump();
            while let Some(p) = self.pending.pop_front() {
                if let Ok(c) = self.chan_accept(&p) {
                    return Ok(c);
                }
            }
            w.step()?;
        }
    }

    /// The peer's name, from the peers file.
    pub fn chan_peer(&self, c: ChanId) -> &str {
        &self.peers[self.chans[self.idx(c)].peer].name
    }

    /// Bytes one record may carry on this channel.
    pub fn max_record(&self, c: ChanId) -> usize {
        let size = self.chans[self.idx(c)].tx.size;
        ((size - REC_HDR) as usize).min(MAX_RECORD)
    }

    /// The pages are gone: forget them without touching them again.
    fn chan_lost(&mut self, i: usize) -> i32 {
        self.chans[i].dead = true;
        self.chan_unmap(i);
        -libc::EPIPE
    }

    /// A broken ring means a misbehaving peer: close the channel.
    fn chan_fail(&mut self, i: usize, err: i32) -> i32 {
        self.chan_shutdown(i, true);
        err
    }

    /// Queues one record, waiting while the ring is full.
    pub fn send(&mut self, c: ChanId, buf: &[u8], timeout_ms: i32) -> Result<(), i32> {
        let i = self.idx(c);
        if self.chans[i].dead {
            return Err(-libc::EPIPE);
        }
        if buf.len() > self.max_record(c) {
            return Err(-libc::EMSGSIZE);
        }
        let mut w = Waiter::new(timeout_ms);
        loop {
            let ch = &mut self.chans[i];
            let (base, len) = (ch.base, ch.len());
            let tx = &mut ch.tx;
            // SAFETY: the ring lies in the live mapping base..base+len.
            match guarded(base, len, || unsafe { tx.put(buf) }) {
                Err(ring::Revoked) => return Err(self.chan_lost(i)),
                Ok(Ok(())) => return Ok(()),
                Ok(Err(e)) if e == -libc::EPROTO => return Err(self.chan_fail(i, e)),
                Ok(Err(e)) if e != -libc::EAGAIN => return Err(e),
                Ok(Err(_)) => {}
            }
            self.chan_check(i)?;
            w.step()?;
        }
    }

    /// Copies the next record into buf and returns its length. A record
    /// longer than buf is an error (-EMSGSIZE) and closes the channel.
    pub fn recv(&mut self, c: ChanId, buf: &mut [u8], timeout_ms: i32) -> Result<usize, i32> {
        let i = self.idx(c);
        if self.chans[i].dead {
            return Err(-libc::EPIPE);
        }
        let mut w = Waiter::new(timeout_ms);
        loop {
            let ch = &mut self.chans[i];
            let (base, len) = (ch.base, ch.len());
            let rx = &mut ch.rx;
            // SAFETY: the ring lies in the live mapping base..base+len.
            match guarded(base, len, || unsafe { rx.get(buf) }) {
                Err(ring::Revoked) => return Err(self.chan_lost(i)),
                Ok(Ok(n)) => return Ok(n),
                Ok(Err(e)) if e != -libc::EAGAIN => return Err(self.chan_fail(i, e)),
                Ok(Err(_)) => {}
            }
            self.chan_check(i)?;
            w.step()?;
        }
    }

    /// Has the peer read every record we sent? Close a channel only then (or
    /// after a timeout): closing tears the rings down at once, and records
    /// still in flight are lost. Err(-EPIPE) once the channel is gone.
    pub fn sent_all(&mut self, c: ChanId) -> Result<bool, i32> {
        let i = self.idx(c);
        if self.chans[i].dead {
            return Err(-libc::EPIPE);
        }
        let ch = &self.chans[i];
        let (base, len, tail, pos) = (ch.base, ch.len(), ch.tx.tail, ch.tx.pos);
        // SAFETY: the peer's tail lies in the live mapping base..base+len.
        match guarded(base, len, || unsafe { ring::load(tail, Ordering::Acquire) }) {
            Err(ring::Revoked) => Err(self.chan_lost(i)),
            Ok(t) if t == pos => Ok(true),
            Ok(_) => {
                self.chan_check(i)?;
                Ok(false)
            }
        }
    }

    /// Tells the peer, unmaps and gives the shared pages back.
    pub fn close(&mut self, c: ChanId) {
        let i = self.idx(c);
        self.chan_shutdown(i, true);
        self.chans.remove(i);
    }
}

impl Drop for G2g {
    fn drop(&mut self) {
        while let Some(c) = self.chans.first().map(|c| c.id) {
            self.close(c);
        }
        sys::close(self.fd);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn ioctl_numbers_match_the_uapi_header() {
        use crate::sys::*;
        // From pkvm_g2g.h, as the C compiler computes them.
        assert_eq!(
            [
                IOC_SELF,
                IOC_LOOKUP,
                IOC_OFFER,
                IOC_ACCEPT,
                IOC_REVOKE,
                IOC_RELEASE,
                IOC_MSG_SEND,
                IOC_MSG_RECV
            ],
            [
                0x8018b900, 0xc018b901, 0xc038b902, 0xc038b903, 0x4010b904, 0x4010b905, 0x4040b906,
                0xc040b907
            ]
        );
    }

    #[test]
    fn identity_matches_the_definition() {
        // SHA-256("pkvm-g2g-id:" || 64 x 0xab || "gui-vm"), computed independently
        // (Python hashlib); the identity is its first 128 bits, little endian.
        let id = super::name_to_ident(&[0xabu8; 64], "gui-vm");
        assert_eq!(
            (id.id_lo, id.id_hi),
            (0xb53e3bbf46dc79a6, 0xdfaee4b0044d9d1f)
        );
        assert_eq!(id.incarnation, 0);
    }
}

/// For the C mock tests only: a Rust client against a C server.
#[cfg(feature = "mock")]
pub mod mock_exports {
    use super::*;
    use std::ffi::CStr;

    #[no_mangle]
    pub extern "C" fn g2g_rs_sigbus_faults() -> c_int {
        crate::ring::faults() as c_int
    }

    /// Connects to `server`, echoes records of many sizes through it, closes.
    /// 0 on success, else the line that failed.
    ///
    /// # Safety
    /// `peers` and `server` must be valid C strings.
    #[no_mangle]
    pub unsafe extern "C" fn g2g_rs_echo_client(
        peers: *const libc::c_char,
        server: *const libc::c_char,
    ) -> c_int {
        // SAFETY: two valid C strings from the test.
        let (peers, server) = unsafe {
            (
                CStr::from_ptr(peers).to_str().unwrap(),
                CStr::from_ptr(server).to_str().unwrap(),
            )
        };
        let Ok(mut g) = G2g::open(Some(peers)) else {
            return line!() as c_int;
        };
        let Ok(c) = g.connect(server, 64, 5000) else {
            return line!() as c_int;
        };
        let max = g.max_record(c);
        let mut back = vec![0u8; MAX_RECORD];
        for (k, &n) in [0usize, 1, 7, 8, 9, 100, 4096, 70_000, max]
            .iter()
            .enumerate()
        {
            let msg: Vec<u8> = (0..n).map(|i| (i * 31 + k) as u8).collect();
            if g.send(c, &msg, 5000).is_err() {
                return line!() as c_int;
            }
            match g.recv(c, &mut back, 5000) {
                Ok(m) if m == n && back[..n] == msg[..] => {}
                _ => return line!() as c_int,
            }
        }
        if g.send(c, &vec![0; max + 1], 0) != Err(-libc::EMSGSIZE) {
            return line!() as c_int;
        }
        g.close(c);
        0
    }
}
