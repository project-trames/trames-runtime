// SPDX-License-Identifier: GPL-3.0-or-later
use super::{Errno, Failure, Transfer, PAGE_SIZE};
use crate::user_access::UserMemory;
use alloc::vec::Vec;

pub struct Local {
    transfer: Transfer,
    // Preserve exactly the source bytes accepted before a destination wait.
    saved: Option<Vec<u8>>,
}
impl Local {
    pub fn new(transfer: Transfer) -> Self {
        Self {
            transfer,
            saved: None,
        }
    }

    pub fn failure(&self, error: Errno) -> Result<u64, Errno> {
        self.transfer.failure(error)
    }

    /// The execution slot lends temporary storage for this step only.
    /// Keep a full page to preserve fragment boundaries for overlapping ranges.
    pub fn progress<M: UserMemory>(
        &mut self,
        memory: &mut M,
        buffer: &mut [u8; PAGE_SIZE as usize],
    ) -> Result<Result<u64, Errno>, M::Fault> {
        loop {
            let part = match self.transfer.span(buffer.len(), true) {
                Ok(Some(part)) => part,
                Ok(None) => return Ok(Ok(self.transfer.copied())),
                Err(error) => return Ok(self.transfer.failure(error)),
            };
            let write = self.transfer.write();
            let word = self.transfer.word();
            let (src, dst) = if write {
                (part.local, part.remote)
            } else {
                (part.remote, part.local)
            };
            let bytes = if let Some(saved) = &self.saved {
                saved.as_slice()
            } else {
                let bytes = &mut buffer[..part.len];
                if word && write {
                    bytes.copy_from_slice(&src.to_le_bytes());
                } else if let Err(error) = memory.load(src, bytes) {
                    if let Failure::Page(fault) = error {
                        return Err(fault);
                    }
                    return Ok(self.transfer.failure(Errno(if word { 5 } else { 14 })));
                }
                bytes
            };
            if let Err(error) = memory.store(dst, bytes) {
                if let Failure::Page(fault) = error {
                    if self.saved.is_none() {
                        self.saved = Some(bytes.to_vec());
                    }
                    return Err(fault);
                }
                return Ok(self
                    .transfer
                    .failure(Errno(if word && write { 5 } else { 14 })));
            }
            self.saved = None;
            match self.transfer.accept(part, part.len) {
                Ok(None) => {}
                Ok(Some(n)) => return Ok(Ok(n)),
                Err(error) => return Ok(Err(error)),
            }
        }
    }
}
