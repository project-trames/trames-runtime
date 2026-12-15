// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux inotify queue. The caller serializes registration, event delivery
//! and consumption. No host locks, callbacks, paths or inode lifetimes here.
use crate::Errno;
use alloc::{
    collections::{BTreeMap, VecDeque},
    vec::Vec,
};

pub const ACCESS: u32 = 1;
pub const MODIFY: u32 = 2;
pub const ATTRIB: u32 = 4;
pub const CLOSE_WRITE: u32 = 8;
pub const CLOSE_NOWRITE: u32 = 16;
pub const OPEN: u32 = 32;
pub const MOVED_FROM: u32 = 64;
pub const MOVED_TO: u32 = 128;
pub const CREATE: u32 = 256;
pub const DELETE: u32 = 512;
pub const DELETE_SELF: u32 = 1024;
pub const MOVE_SELF: u32 = 2048;
pub const UNMOUNT: u32 = 0x2000;
pub const IGNORED: u32 = 0x8000;
pub const ISDIR: u32 = 0x40000000;
pub const ALL: u32 = 0xfff;
pub const MAX_EVENTS: usize = 16384;

pub const ONLYDIR: u32 = 0x01000000;
pub const DONT_FOLLOW: u32 = 0x02000000;
pub const EXCL_UNLINK: u32 = 0x04000000;
pub const MASK_CREATE: u32 = 0x10000000;
pub const MASK_ADD: u32 = 0x20000000;
pub const ONESHOT: u32 = 0x80000000;
pub const OVERFLOW: u32 = 0x4000;
pub const MAX_WATCHES: usize = 8192;

pub fn validate(mask: u32) -> Result<u32, Errno> {
    // libmount passes the output annotation ISDIR along with CREATE.
    let annotations = ISDIR | IGNORED | OVERFLOW | UNMOUNT;
    let valid =
        ALL | annotations | ONLYDIR | DONT_FOLLOW | EXCL_UNLINK | MASK_CREATE | MASK_ADD | ONESHOT;
    if mask == 0 || mask & !valid != 0 || mask & MASK_CREATE != 0 && mask & MASK_ADD != 0 {
        Err(Errno(22))
    } else {
        Ok(mask & !annotations)
    }
}

#[derive(Default)]
pub struct Queue {
    watches: BTreeMap<i32, u32>,
    // A single array of 16K Vec headers exceeds the boot allocator's
    // largest allocation. Chunks also let a partial drain release memory.
    chunks: VecDeque<VecDeque<Vec<u8>>>,
    queued: usize,
    overflow: bool,
    bytes: usize,
    epoch: u64,
}

impl Queue {
    pub fn available(&self) -> usize {
        self.bytes
    }
    pub fn epoch(&self) -> u64 {
        self.epoch
    }
    pub fn mask(&self, wd: i32) -> Option<u32> {
        self.watches.get(&wd).copied()
    }
    pub fn clear_watches(&mut self) {
        self.watches.clear()
    }
    pub fn update(&mut self, wd: i32, mask: u32) -> Result<bool, Errno> {
        let Some(old) = self.watches.get_mut(&wd) else {
            return Ok(false);
        };
        if mask & MASK_CREATE != 0 {
            return Err(Errno(17));
        }
        *old = if mask & MASK_ADD != 0 {
            *old | mask
        } else {
            mask
        };
        Ok(true)
    }
    pub fn set(&mut self, wd: i32, mask: u32) -> Result<(), Errno> {
        if !self.update(wd, mask)? {
            if self.watches.len() >= MAX_WATCHES {
                return Err(Errno(28));
            }
            self.watches.insert(wd, mask);
        }
        Ok(())
    }
    pub fn interested(&self, wd: i32, mask: u32, unlinked: bool) -> bool {
        self.mask(wd)
            .is_some_and(|m| m & mask & ALL != 0 && !(unlinked && m & EXCL_UNLINK != 0))
    }
    /// Return whether the registration is still alive after delivery.
    pub fn send(&mut self, wd: i32, mask: u32, cookie: u32, name: &[u8], unlinked: bool) -> bool {
        if !self.interested(wd, mask, unlinked) {
            return self.mask(wd).is_some();
        }
        self.push(wd, mask, cookie, name);
        if self.watches[&wd] & ONESHOT != 0 {
            self.remove(wd);
            return false;
        }
        true
    }
    /// The kernel reports unmount regardless of the requested event mask.
    pub fn unmount(&mut self, wd: i32) {
        if self.watches.contains_key(&wd) {
            self.push(wd, UNMOUNT, 0, &[]);
            self.remove(wd);
        }
    }
    pub fn remove(&mut self, wd: i32) -> bool {
        if self.watches.remove(&wd).is_none() {
            return false;
        }
        self.push(wd, IGNORED, 0, &[]);
        true
    }
    pub fn overflow(&mut self) {
        self.push(-1, OVERFLOW, 0, &[]);
    }
    fn push(&mut self, wd: i32, mask: u32, cookie: u32, name: &[u8]) {
        let (wd, mask, cookie, name) = if self.queued >= MAX_EVENTS || mask == OVERFLOW {
            if self.overflow {
                return;
            }
            self.overflow = true;
            (-1, OVERFLOW, 0, &[][..])
        } else {
            (wd, mask, cookie, name)
        };
        let len = if name.is_empty() {
            0
        } else {
            (name.len() + 1).next_multiple_of(16)
        };
        let mut bytes = Vec::with_capacity(16 + len);
        bytes.extend(wd.to_le_bytes());
        bytes.extend(mask.to_le_bytes());
        bytes.extend(cookie.to_le_bytes());
        bytes.extend((len as u32).to_le_bytes());
        bytes.extend(name);
        bytes.resize(16 + len, 0);
        if self.chunks.back().and_then(VecDeque::back) == Some(&bytes) {
            return;
        }
        if self.chunks.back().is_none_or(|q| q.len() >= 128) {
            self.chunks.push_back(VecDeque::new())
        }
        self.bytes += bytes.len();
        self.queued += 1;
        self.chunks.back_mut().unwrap().push_back(bytes);
        self.epoch = self.epoch.wrapping_add(1);
    }
    pub fn prefix(&self, count: usize) -> Result<usize, Errno> {
        self.vector_prefix(core::iter::once(count))
    }
    // Linux invokes the inotify read operation separately on each
    // iovec. A short read terminates the vector before the next span.
    pub fn vector_prefix(&self, mut spans: impl Iterator<Item = usize>) -> Result<usize, Errno> {
        if self.queued == 0 {
            return Err(Errno(11));
        }
        let mut n = 0;
        let mut left = 0;
        for record in self.chunks.iter().flatten() {
            if left == 0 {
                let Some(len) = spans.next() else { break };
                left = len;
            }
            if record.len() > left {
                break;
            }
            n += record.len();
            left -= record.len();
        }
        if n == 0 {
            Err(Errno(22))
        } else {
            Ok(n)
        }
    }
    /// Consume complete records only. The Guest probes demand pages before
    /// calling this, so a callback never parks while the queue is borrowed.
    pub fn drain(
        &mut self,
        mut bytes: usize,
        mut emit: impl FnMut(&[u8]) -> Result<(), Errno>,
    ) -> Result<(), Errno> {
        while bytes != 0 {
            let chunk = self.chunks.front_mut().ok_or(Errno(11))?;
            let record = chunk.front().unwrap();
            if record.len() > bytes {
                return Err(Errno(22));
            }
            let record = chunk.pop_front().unwrap();
            if chunk.is_empty() {
                self.chunks.pop_front();
            }
            if record[..4] == (-1i32).to_le_bytes() {
                self.overflow = false
            }
            self.queued -= 1;
            self.bytes -= record.len();
            bytes -= record.len();
            emit(&record)?;
        }
        Ok(())
    }
    pub fn read(&mut self, count: usize) -> Result<Vec<u8>, Errno> {
        let n = self.prefix(count)?;
        let mut bytes = Vec::with_capacity(n);
        self.drain(n, |record| {
            bytes.extend_from_slice(record);
            Ok(())
        })?;
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn masks_one_shot_and_whole_records() {
        let mut q = Queue::default();
        assert_eq!(validate(ISDIR | CREATE), Ok(CREATE));
        assert_eq!(validate(ALL | MASK_ADD | MASK_CREATE), Err(Errno(22)));
        q.set(1, OPEN).unwrap();
        assert_eq!(q.set(1, CREATE | MASK_CREATE), Err(Errno(17)));
        q.set(1, MODIFY | MASK_ADD | ONESHOT | EXCL_UNLINK).unwrap();
        assert!(q.send(1, MODIFY, 0, b"x", true));
        assert_eq!(q.available(), 0);
        assert!(!q.send(1, OPEN, 0, b"x", false));
        assert_eq!(q.vector_prefix([16, 16].into_iter()), Err(Errno(22)));
        assert_eq!(q.vector_prefix([32, 16].into_iter()), Ok(48));
        assert_eq!(q.read(31), Err(Errno(22)));
        assert_eq!(q.available(), 48);
        let first = q.read(47).unwrap();
        assert_eq!(first.len(), 32);
        assert_eq!(first[16], b'x');
        assert_eq!(&first[17..], &[0; 15]);
        assert_eq!(q.read(16).unwrap()[4..8], IGNORED.to_le_bytes());
        assert_eq!(q.prefix(128), Err(Errno(11)));
    }
    #[test]
    fn coalescing_and_overflow_across_chunks() {
        let mut q = Queue::default();
        q.set(2, MOVED_FROM).unwrap();
        for cookie in 1..=MAX_EVENTS as u32 + 3 {
            for _ in 0..2 {
                q.send(2, MOVED_FROM, cookie, b"", false);
            }
        }
        assert_eq!(q.epoch(), (MAX_EVENTS + 1) as u64);
        assert_eq!(q.read(128 * 16).unwrap().len(), 128 * 16);
        q.overflow();
        let tail = q.read(usize::MAX).unwrap();
        assert_eq!(tail.len(), (MAX_EVENTS - 127) * 16);
        assert_eq!(
            &tail[tail.len() - 12..tail.len() - 8],
            &OVERFLOW.to_le_bytes()
        );
        q.overflow();
        assert_eq!(q.available(), 16);
    }
}
