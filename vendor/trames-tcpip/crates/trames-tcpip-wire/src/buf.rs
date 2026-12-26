use crate::{Error, Result};
use alloc::{boxed::Box, vec, vec::Vec};
use core::num::NonZeroU16;
pub const HEADROOM: usize = 96;
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum ChecksumState {
    #[default]
    Unverified,
    Verified,
    Deferred,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GsoMeta {
    Tcp { mss: NonZeroU16 },
}
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PacketMeta {
    pub checksum: ChecksumState,
    pub gso: Option<GsoMeta>,
}

#[derive(Debug)]
pub struct PacketBuf {
    storage: Box<[u8]>,
    start: usize,
    end: usize,
    pub meta: PacketMeta,
}
impl PacketBuf {
    pub fn bytes(&self) -> &[u8] {
        &self.storage[self.start..self.end]
    }
    pub fn bytes_mut(&mut self) -> &mut [u8] {
        &mut self.storage[self.start..self.end]
    }
    pub fn headroom(&self) -> usize {
        self.start
    }
    pub fn tailroom(&self) -> usize {
        self.storage.len() - self.end
    }
    pub fn prepend(&mut self, n: usize) -> Result<&mut [u8]> {
        let old = self.start;
        self.start = old.checked_sub(n).ok_or(Error::TooLarge)?;
        let header = &mut self.storage[self.start..old];
        header.fill(0);
        Ok(header)
    }
    pub fn append(&mut self, data: &[u8]) -> Result<()> {
        if data.len() > self.tailroom() {
            return Err(Error::TooLarge);
        }
        let end = self.end + data.len();
        self.storage[self.end..end].copy_from_slice(data);
        self.end = end;
        Ok(())
    }
    pub fn consume(&mut self, n: usize) -> Result<()> {
        if n > self.bytes().len() {
            return Err(Error::Short);
        }
        self.start += n;
        Ok(())
    }
}
/// Worker-local cache. Callers bound outstanding packets via their queue limits.
pub struct PacketPool {
    free: Vec<Box<[u8]>>,
    size: usize,
    limit: usize,
}
impl PacketPool {
    pub fn new(payload: u16, limit: usize) -> Self {
        Self {
            free: Vec::new(),
            size: HEADROOM + usize::from(payload),
            limit,
        }
    }
    pub fn take(&mut self) -> PacketBuf {
        PacketBuf {
            storage: self
                .free
                .pop()
                .unwrap_or_else(|| vec![0; self.size].into_boxed_slice()),
            start: HEADROOM,
            end: HEADROOM,
            meta: PacketMeta::default(),
        }
    }
    pub fn recycle(&mut self, b: PacketBuf) {
        if self.free.len() < self.limit && b.storage.len() == self.size {
            self.free.push(b.storage)
        }
    }
}
