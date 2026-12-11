// SPDX-FileCopyrightText: 2022-2026 TII (SSRC) and the Ghaf contributors
// SPDX-License-Identifier: Apache-2.0

//! The kernel interface: /dev/pkvm-g2g (include/uapi/linux/pkvm_g2g.h) and
//! the few system calls libg2g makes on it and on /dev/open-dice0.
//!
//! With the `mock` feature the device calls go to the C mock used by the
//! tests (libg2g-test/mock.c) instead of the kernel.

use std::ffi::CStr;
use std::io;
use std::os::raw::{c_int, c_ulong, c_void};

/// Pages per share, at most. Pages are 4 KiB: the device requires it.
pub const MAX_PAGES: u64 = 512;
pub const PAGE: usize = 4096;
/// Words of payload a mailbox message carries.
pub const MSG_WORDS: usize = 4;

/// A VM's name: a 128-bit identity and the incarnation that holds it.
#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Ident {
    pub id_lo: u64,
    pub id_hi: u64,
    pub incarnation: u64,
}

#[repr(C)]
#[derive(Default)]
pub struct Offer {
    pub peer: Ident,
    pub nr_pages: u64,
    pub flags: u64,
    pub handle: u64,
    pub mmap_offset: u64,
}

#[repr(C)]
#[derive(Default)]
pub struct Accept {
    pub owner: Ident,
    pub handle: u64,
    pub nr_pages: u64,
    pub flags: u64,
    pub mmap_offset: u64,
}

#[repr(C)]
#[derive(Default)]
pub struct End {
    pub handle: u64,
    pub flags: u64,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
pub struct Msg {
    pub peer: Ident,
    pub flags: u64,
    pub payload: [u64; MSG_WORDS],
}

const _: () = assert!(std::mem::size_of::<Ident>() == 24);
const _: () = assert!(std::mem::size_of::<Offer>() == 56);
const _: () = assert!(std::mem::size_of::<Accept>() == 56);
const _: () = assert!(std::mem::size_of::<End>() == 16);
const _: () = assert!(std::mem::size_of::<Msg>() == 64);

// _IOC() of asm-generic/ioctl.h, as arm64 uses it.
const fn ioc(dir: c_ulong, nr: c_ulong, size: usize) -> c_ulong {
    dir << 30 | (size as c_ulong) << 16 | 0xB9 << 8 | nr
}
const W: c_ulong = 1;
const R: c_ulong = 2;
pub const IOC_SELF: c_ulong = ioc(R, 0x00, 24);
pub const IOC_LOOKUP: c_ulong = ioc(R | W, 0x01, 24);
pub const IOC_OFFER: c_ulong = ioc(R | W, 0x02, 56);
pub const IOC_ACCEPT: c_ulong = ioc(R | W, 0x03, 56);
pub const IOC_REVOKE: c_ulong = ioc(W, 0x04, 16);
pub const IOC_RELEASE: c_ulong = ioc(W, 0x05, 16);
pub const IOC_MSG_SEND: c_ulong = ioc(W, 0x06, 64);
pub const IOC_MSG_RECV: c_ulong = ioc(R | W, 0x07, 64);

#[cfg(feature = "mock")]
extern "C" {
    fn mock_open(path: *const libc::c_char, flags: c_int, ...) -> c_int;
    fn mock_close(fd: c_int) -> c_int;
    fn mock_read(fd: c_int, buf: *mut c_void, n: usize) -> isize;
    fn mock_mmap(
        a: *mut c_void,
        len: usize,
        prot: c_int,
        flags: c_int,
        fd: c_int,
        off: libc::off_t,
    ) -> *mut c_void;
    fn mock_munmap(a: *mut c_void, len: usize) -> c_int;
    fn mock_ioctl(fd: c_int, req: c_ulong, ...) -> c_int;
}

/// The errno of the last failed call, as a negative value.
pub fn neg_errno() -> i32 {
    -io::Error::last_os_error()
        .raw_os_error()
        .unwrap_or(libc::EIO)
}

pub fn open(path: &CStr, flags: c_int) -> Result<c_int, i32> {
    #[cfg(feature = "mock")]
    let fd = unsafe { mock_open(path.as_ptr(), flags) };
    #[cfg(not(feature = "mock"))]
    let fd = unsafe { libc::open(path.as_ptr(), flags) };
    if fd < 0 {
        Err(neg_errno())
    } else {
        Ok(fd)
    }
}

pub fn close(fd: c_int) {
    #[cfg(feature = "mock")]
    unsafe {
        mock_close(fd);
    }
    #[cfg(not(feature = "mock"))]
    unsafe {
        libc::close(fd);
    }
}

pub fn read(fd: c_int, buf: &mut [u8]) -> isize {
    #[cfg(feature = "mock")]
    return unsafe { mock_read(fd, buf.as_mut_ptr().cast(), buf.len()) };
    #[cfg(not(feature = "mock"))]
    return unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
}

/// mmap(NULL, len, prot, MAP_SHARED, fd, off).
pub fn mmap_shared(len: usize, prot: c_int, fd: c_int, off: u64) -> Result<*mut u8, i32> {
    #[cfg(feature = "mock")]
    let p = unsafe {
        mock_mmap(
            std::ptr::null_mut(),
            len,
            prot,
            libc::MAP_SHARED,
            fd,
            off as libc::off_t,
        )
    };
    #[cfg(not(feature = "mock"))]
    let p = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            len,
            prot,
            libc::MAP_SHARED,
            fd,
            off as libc::off_t,
        )
    };
    if p == libc::MAP_FAILED {
        Err(neg_errno())
    } else {
        Ok(p.cast())
    }
}

pub fn munmap(p: *mut u8, len: usize) {
    #[cfg(feature = "mock")]
    unsafe {
        mock_munmap(p.cast(), len);
    }
    #[cfg(not(feature = "mock"))]
    unsafe {
        libc::munmap(p.cast(), len);
    }
}

/// ioctl(fd, req, arg): Ok, or the negative errno.
///
/// # Safety
/// `arg` must be the structure `req` expects.
pub unsafe fn ioctl<T>(fd: c_int, req: c_ulong, arg: *mut T) -> Result<(), i32> {
    #[cfg(feature = "mock")]
    let r = mock_ioctl(fd, req, arg as *mut c_void);
    #[cfg(not(feature = "mock"))]
    let r = libc::ioctl(fd, req as _, arg as *mut c_void);
    if r < 0 {
        Err(neg_errno())
    } else {
        Ok(())
    }
}
