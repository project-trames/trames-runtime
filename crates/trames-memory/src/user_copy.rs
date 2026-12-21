// SPDX-License-Identifier: GPL-3.0-or-later
//! Owned fragments of one faultable user copy. This adds no memory policy:
//! every new fragment uses the caller's ordinary CpuMemory read/write model.
use crate::{CpuMemory, MemoryError, PAGE_SIZE};
use alloc::{collections::VecDeque, sync::Arc};
use trames_shared::memory::RetainedIndex;
use trames_shared::prelude::*;

#[derive(Default)]
pub struct CopiedInput {
    fragments: RetainedIndex<[u8]>,
}
impl CopiedInput {
    pub fn clear(&self) {
        self.fragments.clear();
    }
    pub fn read(
        &self,
        memory: &impl CpuMemory,
        address: u64,
        output: &mut [u8],
    ) -> Result<(), MemoryError> {
        if !memory.async_faults_possible() {
            return memory.read(address, output);
        }
        let mut copied = 0;
        while copied < output.len() {
            let at = address
                .checked_add(copied as u64)
                .ok_or(MemoryError::InvalidRange)?;
            let count = (output.len() - copied).min((PAGE_SIZE - at % PAGE_SIZE) as usize);
            let key = (u128::from(at) << 64) | count as u128;
            let cached = self.fragments.get(key);
            if let Some(bytes) = cached {
                output[copied..copied + count].copy_from_slice(&bytes);
            } else {
                memory.read(at, &mut output[copied..copied + count])?;
                self.fragments
                    .insert(key, Arc::from(&output[copied..copied + count]));
            }
            copied += count;
        }
        Ok(())
    }
}
/// One common output stays inline; additional writes only allocate when a
/// provider actually emits more than one independently addressed fragment.
#[derive(Default)]
pub struct CopiedOutput {
    first: Option<Write>,
    rest: VecDeque<Write>,
}
struct Write {
    address: u64,
    bytes: Bytes,
    copied: usize,
    scalar: bool,
}
enum Bytes {
    Inline { bytes: [u8; 64], len: usize },
    Owned(Vec<u8>),
    Zero(usize),
}
impl Bytes {
    fn len(&self) -> usize {
        match self {
            Self::Inline { len, .. } | Self::Zero(len) => *len,
            Self::Owned(bytes) => bytes.len(),
        }
    }
}
impl CopiedOutput {
    fn append(&mut self, write: Write) {
        if self.first.is_none() {
            self.first = Some(write);
        } else {
            self.rest.push_back(write);
        }
    }
    pub fn push(&mut self, address: u64, bytes: Vec<u8>) {
        self.append(Write {
            address,
            bytes: Bytes::Owned(bytes),
            copied: 0,
            scalar: false,
        });
    }
    /// Record zero-fill without allocating a user-sized intermediate buffer.
    pub fn push_zero(&mut self, address: u64, len: usize) {
        self.append(Write {
            address,
            bytes: Bytes::Zero(len),
            copied: 0,
            scalar: false,
        });
    }
    pub fn push_slice(&mut self, address: u64, data: &[u8]) {
        self.push_part(address, data, false);
    }
    /// One put_user-style store uses the ordinary memory model as one scalar;
    /// it is not converted into independent stores on either side of a page.
    pub fn push_scalar(&mut self, address: u64, data: &[u8]) {
        self.push_part(address, data, true);
    }
    fn push_part(&mut self, address: u64, data: &[u8], scalar: bool) {
        let bytes = if data.len() <= 64 {
            let mut bytes = [0; 64];
            bytes[..data.len()].copy_from_slice(data);
            Bytes::Inline {
                bytes,
                len: data.len(),
            }
        } else {
            Bytes::Owned(data.to_vec())
        };
        self.append(Write {
            address,
            bytes,
            copied: 0,
            scalar,
        });
    }
    pub fn is_empty(&self) -> bool {
        self.first.is_none()
    }
    pub fn progress(&mut self, memory: &mut impl CpuMemory) -> Result<(), MemoryError> {
        while let Some(write) = &mut self.first {
            let bytes = &write.bytes;
            while write.copied < bytes.len() {
                let at = write
                    .address
                    .checked_add(write.copied as u64)
                    .ok_or(MemoryError::InvalidRange)?;
                let count = if write.scalar {
                    bytes.len() - write.copied
                } else {
                    (bytes.len() - write.copied).min((PAGE_SIZE - at % PAGE_SIZE) as usize)
                };
                let range = write.copied..write.copied + count;
                let data = match bytes {
                    Bytes::Inline { bytes, .. } => &bytes[range],
                    Bytes::Owned(bytes) => &bytes[range],
                    Bytes::Zero(_) => &[0; PAGE_SIZE as usize][..count],
                };
                memory.write(at, data)?;
                write.copied += count;
            }
            self.first = self.rest.pop_front();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Memory, Permissions};
    #[test]
    fn retry_preserves_only_completed_fragments_until_clear() {
        let mut mm = Memory::default();
        mm.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        mm.owner.mm.note_async_provider();
        mm.write(0x1ffd, b"one").unwrap();
        let input = CopiedInput::default();
        let mut bytes = [0; 6];
        assert!(input.read(&mm, 0x1ffd, &mut bytes).is_err());
        mm.map(0x2000, PAGE_SIZE, Permissions::RW).unwrap();
        mm.write(0x1ffd, b"twonew").unwrap();
        input.read(&mm, 0x1ffd, &mut bytes).unwrap();
        assert_eq!(bytes, *b"onenew");
        let mut short = [0; 2];
        input.read(&mm, 0x1ffd, &mut short).unwrap();
        assert_eq!(short, *b"tw");
        input.clear();
        input.read(&mm, 0x1ffd, &mut bytes).unwrap();
        assert_eq!(bytes, *b"twonew");
    }
}
