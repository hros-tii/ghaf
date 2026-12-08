// SPDX-FileCopyrightText: 2022-2026 TII (SSRC) and the Ghaf contributors
// SPDX-License-Identifier: Apache-2.0

//! The authority hash from this VM's DICE handover (/dev/open-dice0).
//!
//! pvmfw leaves the VM a DICE handover: a CBOR map {1: CDI_Attest, 2: CDI_Seal,
//! 3: DICE chain}. The chain is an array [root COSE_Key, cert, ..., cert] whose
//! last certificate describes this VM. Each certificate is a COSE_Sign1
//! [protected, unprotected, payload, signature]; the payload is a CWT map, and
//! its authorityHash claim (-4670549) is the hash of the key that signed this
//! VM. The CDIs are secrets: they are skipped, never copied or printed.

use crate::sys;

const CWT_AUTHORITY_HASH: i64 = -4670549;
const MAX_DEPTH: u32 = 16;

struct Cbor<'a> {
    b: &'a [u8],
    p: usize,
}

impl<'a> Cbor<'a> {
    fn new(b: &'a [u8]) -> Self {
        Cbor { b, p: 0 }
    }

    fn left(&self) -> usize {
        self.b.len() - self.p
    }

    /// An item head: its major type and argument. Rejects indefinite lengths.
    fn head(&mut self) -> Option<(u8, u64)> {
        let ib = *self.b.get(self.p)?;
        self.p += 1;
        let (major, ai) = (ib >> 5, ib & 0x1f);
        if ai < 24 {
            return Some((major, ai as u64));
        }
        if ai > 27 {
            return None;
        }
        let n = 1usize << (ai - 24);
        if self.left() < n {
            return None;
        }
        let mut arg = 0u64;
        for _ in 0..n {
            arg = arg << 8 | self.b[self.p] as u64;
            self.p += 1;
        }
        Some((major, arg))
    }

    fn skip(&mut self, depth: u32) -> Option<()> {
        if depth > MAX_DEPTH {
            return None;
        }
        let (major, arg) = self.head()?;
        match major {
            0 | 1 | 7 => Some(()),
            2 | 3 => {
                if (self.left() as u64) < arg {
                    return None;
                }
                self.p += arg as usize;
                Some(())
            }
            4 => {
                for _ in 0..arg {
                    self.skip(depth + 1)?;
                }
                Some(())
            }
            5 => {
                for _ in 0..arg.checked_mul(2)? {
                    self.skip(depth + 1)?;
                }
                Some(())
            }
            6 => self.skip(depth + 1),
            _ => None,
        }
    }

    fn bstr(&mut self) -> Option<&'a [u8]> {
        let (major, len) = self.head()?;
        if major != 2 || (self.left() as u64) < len {
            return None;
        }
        let s = &self.b[self.p..self.p + len as usize];
        self.p += len as usize;
        Some(s)
    }

    fn int(&mut self) -> Option<i64> {
        let (major, arg) = self.head()?;
        if (major != 0 && major != 1) || arg > i64::MAX as u64 {
            return None;
        }
        Some(if major == 0 {
            arg as i64
        } else {
            -1 - arg as i64
        })
    }
}

/// The authority hash in the last certificate of the handover's DICE chain.
pub fn authority_hash(handover: &[u8]) -> Option<[u8; 64]> {
    let mut c = Cbor::new(handover);
    let (major, n) = c.head()?;
    if major != 5 {
        return None;
    }
    let mut chain = None;
    for _ in 0..n {
        let key = c.int()?;
        if key == 3 {
            chain = Some(c.p);
        }
        c.skip(0)?;
    }
    c.p = chain?;

    let (major, len) = c.head()?;
    if major != 4 || len < 2 {
        return None;
    }
    for _ in 0..len - 1 {
        c.skip(0)?; // the root key and every certificate but the last
    }
    let (mut major, mut len) = c.head()?;
    if major == 6 {
        (major, len) = c.head()?; // optional COSE_Sign1 tag
    }
    if major != 4 || len != 4 {
        return None;
    }
    c.skip(0)?;
    c.skip(0)?;
    let payload = c.bstr()?;

    let mut cwt = Cbor::new(payload);
    let (major, n) = cwt.head()?;
    if major != 5 {
        return None;
    }
    for _ in 0..n {
        if cwt.int()? == CWT_AUTHORITY_HASH {
            let v = cwt.bstr()?;
            return v.try_into().ok();
        }
        cwt.skip(0)?;
    }
    None
}

/// Reads /dev/open-dice0 (never writes it: a write wipes it).
pub fn read_authority_hash() -> Result<[u8; 64], String> {
    let dev = c"/dev/open-dice0";
    let fd = sys::open(dev, libc::O_RDONLY | libc::O_CLOEXEC)
        .map_err(|e| format!("/dev/open-dice0: {}", crate::strerror(e)))?;
    let mut size = [0u8; std::mem::size_of::<libc::c_ulong>()];
    let n = sys::read(fd, &mut size);
    let size = libc::c_ulong::from_ne_bytes(size) as usize;
    if n != std::mem::size_of::<libc::c_ulong>() as isize || size == 0 {
        sys::close(fd);
        return Err("/dev/open-dice0: cannot read its size".into());
    }
    let map = sys::mmap_shared(size, libc::PROT_READ, fd, 0);
    sys::close(fd);
    let map = map.map_err(|e| format!("mmap of /dev/open-dice0: {}", crate::strerror(e)))?;
    // SAFETY: a read-only mapping of `size` bytes that only this process holds.
    let hash = authority_hash(unsafe { std::slice::from_raw_parts(map, size) });
    sys::munmap(map, size);
    hash.ok_or_else(|| "/dev/open-dice0: no authority hash in the DICE chain".into())
}

#[cfg(test)]
mod tests {
    use super::authority_hash;

    fn head(major: u8, n: u64) -> Vec<u8> {
        match n {
            0..=23 => vec![major << 5 | n as u8],
            24..=255 => vec![major << 5 | 24, n as u8],
            _ => vec![major << 5 | 25, (n >> 8) as u8, n as u8],
        }
    }
    fn int(v: i64) -> Vec<u8> {
        if v >= 0 {
            head(0, v as u64)
        } else {
            let a = (-1 - v) as u64;
            vec![
                1 << 5 | 26,
                (a >> 24) as u8,
                (a >> 16) as u8,
                (a >> 8) as u8,
                a as u8,
            ]
        }
    }
    fn bstr(b: &[u8]) -> Vec<u8> {
        let mut v = head(2, b.len() as u64);
        v.extend_from_slice(b);
        v
    }

    /// The same handover the C mock builds.
    fn handover(auth: &[u8; 64], tagged: bool) -> Vec<u8> {
        let mut cwt = head(5, 2);
        cwt.extend(int(-4670545));
        cwt.extend(bstr(&[0; 32]));
        cwt.extend(int(-4670549));
        cwt.extend(bstr(auth));
        let mut cert = if tagged { vec![0xd2] } else { vec![] };
        cert.extend(head(4, 4));
        cert.extend(bstr(b"\xa1\x01\x27"));
        cert.extend(head(5, 0));
        cert.extend(bstr(&cwt));
        cert.extend(bstr(&[0; 64]));
        let mut h = head(5, 3);
        for k in [1, 2] {
            h.extend(int(k));
            h.extend(bstr(&[0x55; 32]));
        }
        h.extend(int(3));
        h.extend(head(4, 2));
        h.extend([0xa1, 0x01, 0x01]); // root key {1: 1}
        h.extend(cert);
        h
    }

    #[test]
    fn finds_the_hash() {
        let mut auth = [0u8; 64];
        auth.iter_mut().enumerate().for_each(|(i, b)| *b = i as u8);
        assert_eq!(authority_hash(&handover(&auth, false)), Some(auth));
        assert_eq!(authority_hash(&handover(&auth, true)), Some(auth));
    }

    #[test]
    fn rejects_garbage_without_panicking() {
        let good = handover(&[9; 64], false);
        for n in 0..good.len() {
            assert_eq!(authority_hash(&good[..n]), None, "truncated at {n}");
        }
        for i in 0..good.len() {
            for x in [0x00, 0x1f, 0x5f, 0x9b, 0xbf, 0xff] {
                let mut v = good.clone();
                v[i] = x;
                let _ = authority_hash(&v);
            }
        }
        // Deep nesting is refused, not recursed into without bound.
        let mut deep = vec![0xa1, 0x03];
        deep.extend(std::iter::repeat_n(0x81, 10_000));
        assert_eq!(authority_hash(&deep), None);
    }
}
