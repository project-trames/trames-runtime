// SPDX-License-Identifier: GPL-3.0-or-later
//! The AIO file VMA survives fork; its current-mm context identity does not.
use super::*;
use core::sync::atomic::{AtomicU64, Ordering};
use trames_memory::{MappingCleanup, MappingRemap, MemoryError};
#[cfg(test)]
#[path = "mapping_tests.rs"]
mod tests;

pub(super) struct Mapping {
    pub(super) address: AtomicU64,
    pub(super) length: u64,
    mm: u64,
    context: Weak<Context>,
}
impl Mapping {
    pub(super) fn new(mm: u64, address: u64, length: u64, context: Weak<Context>) -> Arc<Self> {
        Arc::new(Self {
            mm,
            address: address.into(),
            length,
            context,
        })
    }
    pub(super) fn address(&self) -> u64 {
        self.address.load(Ordering::Relaxed)
    }
}
impl MappingRemap for Mapping {
    fn remapped(&self, mm: u64, address: u64) -> Result<(), MemoryError> {
        let context = self.context.upgrade().ok_or(MemoryError::BackingIo(22))?;
        let state = context.state.lock().unwrap();
        if self.mm != mm || state.dead {
            return Err(MemoryError::BackingIo(22));
        }
        self.address.store(address, Ordering::Relaxed);
        Ok(())
    }
}
impl MappingCleanup for Mapping {
    fn cleanup(&self, memory: &mut trames_memory::Memory) -> Result<(), MemoryError> {
        // Linux kill_ioctx uses the recorded mmap_base/mmap_size range, even
        // after an application has replaced pages there. Its vm_munmap return
        // is ignored; a second kill must not perform another range unmap.
        let _ = memory.unmap(self.address(), self.length);
        Ok(())
    }
}
