// SPDX-FileCopyrightText: 2022-2026 TII (SSRC) and the Ghaf contributors
// SPDX-License-Identifier: Apache-2.0

//! Memory shared with an untrusted peer: the byte rings, and the SIGBUS guard
//! around every access to them.
//!
//! A ring is single-producer, single-consumer, and carries records: an 8-byte
//! header (u32 length, u32 zero) and the payload, padded to 8 bytes. A payload
//! may wrap around the end. head and tail are byte counts that only grow; the
//! producer owns head, the consumer tail. Each side keeps its own index
//! privately and only publishes it, so the peer cannot rewind or skip it; the
//! index read from the peer is checked before use. The ring size comes from
//! the caller, never from shared memory. Same layout as g2g_ring.h.
//!
//! The peer writes this memory whenever it likes, so it is only ever touched
//! through atomic loads and stores, never through Rust references.

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::Once;

pub const REC_HDR: u64 = 8;

pub fn rec_space(len: u64) -> u64 {
    REC_HDR + ((len + 7) & !7)
}

/// Copies n bytes out of shared memory.
///
/// # Safety
/// `src..src+dst.len()` must be mapped.
pub unsafe fn copy_from_shared(src: *const u8, dst: &mut [u8]) {
    let n = dst.len();
    let mut i = 0;
    while i < n && !(src as usize + i).is_multiple_of(8) {
        dst[i] = (*(src.add(i) as *const AtomicU8)).load(Ordering::Relaxed);
        i += 1;
    }
    while i + 8 <= n {
        let v = (*(src.add(i) as *const AtomicU64)).load(Ordering::Relaxed);
        dst[i..i + 8].copy_from_slice(&v.to_ne_bytes());
        i += 8;
    }
    while i < n {
        dst[i] = (*(src.add(i) as *const AtomicU8)).load(Ordering::Relaxed);
        i += 1;
    }
}

/// Copies bytes into shared memory.
///
/// # Safety
/// `dst..dst+src.len()` must be mapped writable.
pub unsafe fn copy_to_shared(dst: *mut u8, src: &[u8]) {
    let n = src.len();
    let mut i = 0;
    while i < n && !(dst as usize + i).is_multiple_of(8) {
        (*(dst.add(i) as *const AtomicU8)).store(src[i], Ordering::Relaxed);
        i += 1;
    }
    while i + 8 <= n {
        let v = u64::from_ne_bytes(src[i..i + 8].try_into().unwrap());
        (*(dst.add(i) as *const AtomicU64)).store(v, Ordering::Relaxed);
        i += 8;
    }
    while i < n {
        (*(dst.add(i) as *const AtomicU8)).store(src[i], Ordering::Relaxed);
        i += 1;
    }
}

/// # Safety
/// `p` must be mapped and 8-byte aligned.
pub unsafe fn load(p: *const u8, o: Ordering) -> u64 {
    (*(p as *const AtomicU64)).load(o)
}

/// # Safety
/// `p` must be mapped writable and 8-byte aligned.
pub unsafe fn store(p: *mut u8, v: u64, o: Ordering) {
    (*(p as *const AtomicU64)).store(v, o)
}

pub struct Ring {
    pub head: *mut u8, // shared, written by the producer
    pub tail: *mut u8, // shared, written by the consumer
    pub data: *mut u8, // shared, size bytes
    pub size: u64,     // a multiple of 8, from the caller
    pub pos: u64,      // this side's own index (head or tail)
}

impl Ring {
    pub const fn empty() -> Ring {
        Ring {
            head: std::ptr::null_mut(),
            tail: std::ptr::null_mut(),
            data: std::ptr::null_mut(),
            size: 8,
            pos: 0,
        }
    }

    unsafe fn write(&self, at: u64, src: &[u8]) {
        let off = at % self.size;
        let first = ((self.size - off) as usize).min(src.len());
        copy_to_shared(self.data.add(off as usize), &src[..first]);
        copy_to_shared(self.data, &src[first..]);
    }

    unsafe fn read(&self, at: u64, dst: &mut [u8]) {
        let off = at % self.size;
        let first = ((self.size - off) as usize).min(dst.len());
        copy_from_shared(self.data.add(off as usize), &mut dst[..first]);
        copy_from_shared(self.data, &mut dst[first..]);
    }

    /// Producer: Err(-EAGAIN) when full, -EMSGSIZE, or -EPROTO if the peer's tail is bad.
    ///
    /// # Safety
    /// The ring's memory must be mapped; run it under [`guarded`].
    pub unsafe fn put(&mut self, buf: &[u8]) -> Result<(), i32> {
        let len = u32::try_from(buf.len()).map_err(|_| -libc::EMSGSIZE)?;
        let need = rec_space(len as u64);
        if need > self.size {
            return Err(-libc::EMSGSIZE);
        }
        let tail = load(self.tail, Ordering::Acquire);
        let used = self.pos.wrapping_sub(tail);
        if used > self.size || used & 7 != 0 {
            return Err(-libc::EPROTO);
        }
        if self.size - used < need {
            return Err(-libc::EAGAIN);
        }
        let mut hdr = [0u8; 8];
        hdr[..4].copy_from_slice(&len.to_ne_bytes());
        self.write(self.pos, &hdr);
        self.write(self.pos + REC_HDR, buf);
        self.pos += need;
        store(self.head, self.pos, Ordering::Release);
        Ok(())
    }

    /// Consumer: copies the next record into buf and returns its length;
    /// -EAGAIN when empty, -EMSGSIZE if it is longer than buf, -EPROTO if the
    /// peer's head or the record header is bad.
    ///
    /// # Safety
    /// The ring's memory must be mapped; run it under [`guarded`].
    pub unsafe fn get(&mut self, buf: &mut [u8]) -> Result<usize, i32> {
        let head = load(self.head, Ordering::Acquire);
        let avail = head.wrapping_sub(self.pos);
        if avail > self.size || avail & 7 != 0 {
            return Err(-libc::EPROTO);
        }
        if avail == 0 {
            return Err(-libc::EAGAIN);
        }
        let mut hdr = [0u8; 8];
        self.read(self.pos, &mut hdr); // copied once, then trusted
        let len = u32::from_ne_bytes(hdr[..4].try_into().unwrap()) as u64;
        let zero = u32::from_ne_bytes(hdr[4..].try_into().unwrap());
        let need = rec_space(len);
        if zero != 0 || need > avail {
            return Err(-libc::EPROTO);
        }
        if len > buf.len() as u64 {
            return Err(-libc::EMSGSIZE);
        }
        self.read(self.pos + REC_HDR, &mut buf[..len as usize]);
        self.pos += need;
        store(self.tail, self.pos, Ordering::Release);
        Ok(len as usize)
    }
}

// --- the SIGBUS guard --------------------------------------------------------
//
// The owner can take a channel's pages back at any moment (a client that exits
// or crashes without closing has them revoked when its file closes), and the
// borrower's next access then raises SIGBUS. While shared memory is touched,
// the handler below maps a private zero page over the faulting page and lets
// the access go on there; the caller then throws away what it read and treats
// the channel as lost. No longjmp, so nothing is skipped on the Rust side. A
// SIGBUS outside a guarded access goes to the previous handler.

static GUARD_LO: AtomicUsize = AtomicUsize::new(0);
static GUARD_HI: AtomicUsize = AtomicUsize::new(0);
static FAULTED: AtomicBool = AtomicBool::new(false);
static FAULTS: AtomicUsize = AtomicUsize::new(0);
static INSTALL: Once = Once::new();
static mut OLD: std::mem::MaybeUninit<libc::sigaction> = std::mem::MaybeUninit::uninit();

extern "C" fn on_sigbus(sig: libc::c_int, si: *mut libc::siginfo_t, uc: *mut libc::c_void) {
    // SAFETY: the kernel passes a valid siginfo with SA_SIGINFO.
    let addr = unsafe { (*si).si_addr() } as usize;
    let (lo, hi) = (
        GUARD_LO.load(Ordering::Relaxed),
        GUARD_HI.load(Ordering::Relaxed),
    );
    if lo != 0 && addr >= lo && addr < hi {
        let page = addr & !(crate::sys::PAGE - 1);
        // SAFETY: replaces one page of the guarded mapping, nothing else.
        let p = unsafe {
            libc::mmap(
                page as *mut libc::c_void,
                crate::sys::PAGE,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_FIXED | libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        if p != libc::MAP_FAILED {
            FAULTED.store(true, Ordering::Relaxed);
            FAULTS.fetch_add(1, Ordering::Relaxed);
            return;
        }
    }
    // SAFETY: OLD was written before this handler was installed.
    unsafe {
        let old = &*std::ptr::addr_of!(OLD).cast::<libc::sigaction>();
        if old.sa_flags & libc::SA_SIGINFO != 0 {
            let f: extern "C" fn(libc::c_int, *mut libc::siginfo_t, *mut libc::c_void) =
                std::mem::transmute(old.sa_sigaction);
            f(sig, si, uc);
        } else if old.sa_sigaction != libc::SIG_IGN && old.sa_sigaction != libc::SIG_DFL {
            let f: extern "C" fn(libc::c_int) = std::mem::transmute(old.sa_sigaction);
            f(sig);
        } else {
            libc::signal(libc::SIGBUS, libc::SIG_DFL);
            libc::raise(libc::SIGBUS);
        }
    }
}

/// How many faults on revoked pages the guard has absorbed.
pub fn faults() -> usize {
    FAULTS.load(Ordering::Relaxed)
}

pub fn install_guard() {
    INSTALL.call_once(|| unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = on_sigbus as *const () as usize;
        sa.sa_flags = libc::SA_SIGINFO;
        libc::sigemptyset(&mut sa.sa_mask);
        libc::sigaction(libc::SIGBUS, &sa, std::ptr::addr_of_mut!(OLD).cast());
    });
}

/// The shared region was taken away (revoked) during a guarded access.
#[derive(Debug, PartialEq, Eq)]
pub struct Revoked;

/// Runs `f`, which touches the shared region `base..base+len`. Err(Revoked)
/// if the region was taken away meanwhile: whatever `f` read is then garbage.
pub fn guarded<R>(base: *mut u8, len: usize, f: impl FnOnce() -> R) -> Result<R, Revoked> {
    FAULTED.store(false, Ordering::Relaxed);
    GUARD_HI.store(base as usize + len, Ordering::Relaxed);
    GUARD_LO.store(base as usize, Ordering::SeqCst);
    let r = f();
    GUARD_LO.store(0, Ordering::SeqCst);
    if FAULTED.swap(false, Ordering::Relaxed) {
        Err(Revoked)
    } else {
        Ok(r)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Shared {
        mem: Vec<u64>,
    }
    impl Shared {
        fn ring(&mut self, size: u64) -> Ring {
            let base = self.mem.as_mut_ptr() as *mut u8;
            unsafe {
                Ring {
                    head: base,
                    tail: base.add(64),
                    data: base.add(128),
                    size,
                    pos: 0,
                }
            }
        }
    }

    #[test]
    fn records_wrap_and_keep_order() {
        let mut s = Shared {
            mem: vec![0; (128 + 256) / 8],
        };
        let (mut tx, mut rx) = (s.ring(256), s.ring(256));
        let mut buf = [0u8; 300];
        for round in 0..200u32 {
            let len = (round * 37 % 120) as usize;
            let msg: Vec<u8> = (0..len).map(|i| (i as u32 + round) as u8).collect();
            unsafe {
                tx.put(&msg).unwrap();
                assert_eq!(rx.get(&mut buf), Ok(len));
            }
            assert_eq!(&buf[..len], &msg[..]);
        }
        unsafe {
            assert_eq!(rx.get(&mut buf), Err(-libc::EAGAIN));
            while tx.put(&[1; 40]).is_ok() {}
            assert_eq!(tx.put(&[1; 40]), Err(-libc::EAGAIN));
            assert_eq!(tx.put(&[0; 300]), Err(-libc::EMSGSIZE));
            assert_eq!(rx.get(&mut buf[..10]), Err(-libc::EMSGSIZE));
        }
    }

    #[test]
    fn a_hostile_peer_gets_eproto() {
        let mut s = Shared {
            mem: vec![0; (128 + 256) / 8],
        };
        let base = s.mem.as_mut_ptr() as *mut u8;
        let (mut tx, mut rx) = (s.ring(256), s.ring(256));
        let mut buf = [0u8; 300];
        unsafe {
            store(base, 512, Ordering::Relaxed); // head beyond the ring
            assert_eq!(rx.get(&mut buf), Err(-libc::EPROTO));
            store(base, 12, Ordering::Relaxed); // not a multiple of 8
            assert_eq!(rx.get(&mut buf), Err(-libc::EPROTO));
            store(base, 16, Ordering::Relaxed); // a record claiming 200 bytes
            store(base.add(128), 200, Ordering::Relaxed);
            assert_eq!(rx.get(&mut buf), Err(-libc::EPROTO));
            store(base.add(128), 1 << 32 | 4, Ordering::Relaxed); // nonzero pad
            assert_eq!(rx.get(&mut buf), Err(-libc::EPROTO));
            store(base.add(64), 1000, Ordering::Relaxed); // tail ahead of us
            assert_eq!(tx.put(b"x"), Err(-libc::EPROTO));
        }
    }

    #[test]
    fn guard_turns_a_revoked_page_into_an_error() {
        install_guard();
        unsafe {
            let fd = libc::memfd_create(c"t".as_ptr(), 0);
            libc::ftruncate(fd, 8192);
            let p = libc::mmap(
                std::ptr::null_mut(),
                8192,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                0,
            ) as *mut u8;
            store(p, 7, Ordering::Relaxed);
            assert_eq!(guarded(p, 8192, || load(p, Ordering::Relaxed)), Ok(7));
            libc::ftruncate(fd, 0); // what a revoke looks like
            let mut buf = [0u8; 8192];
            assert_eq!(
                guarded(p, 8192, || copy_from_shared(p, &mut buf)),
                Err(Revoked)
            );
            // Both pages are private zero pages now: later accesses no longer fault.
            assert_eq!(
                guarded(p, 8192, || store(p.add(4096), 1, Ordering::Relaxed)),
                Ok(())
            );
            libc::munmap(p.cast(), 8192);
            libc::close(fd);
        }
    }
}
