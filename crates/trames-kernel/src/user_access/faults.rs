// SPDX-License-Identifier: GPL-3.0-or-later
//! Test memory that suspends a copy on one selected page.
use alloc::{boxed::Box, sync::Arc};
use trames_memory::{Access, CpuMemory, Memory, MemoryError, PageWait, Permissions, PAGE_SIZE};
pub(crate) struct Faults {
    pub(crate) memory: Memory,
    blocked: u64,
    pub(crate) on_copy: Option<Box<dyn Fn(u64)>>,
    pub(crate) wait: Arc<PageWait>,
}
impl Faults {
    pub(crate) fn new(blocked: u64) -> Self {
        let mut memory = Memory::default();
        memory.map(0x1000, 16 * PAGE_SIZE, Permissions::RW).unwrap();
        Self {
            memory,
            blocked,
            on_copy: None,
            wait: Arc::default(),
        }
    }
    fn check_fault(&self, address: u64, size: usize) -> Result<(), MemoryError> {
        if let Some(callback) = &self.on_copy {
            callback(address);
        }
        if address < self.blocked + PAGE_SIZE
            && address.saturating_add(size as u64) > self.blocked
            && !self.wait.ready()
        {
            Err(self.wait.fault(address.max(self.blocked)))
        } else {
            Ok(())
        }
    }
}
impl CpuMemory for Faults {
    fn guest_va_limit(&self) -> u64 {
        self.memory.va_limit()
    }
    fn mapped_at_or_after(&self, address: u64) -> bool {
        self.memory.mapped_at_or_after(address)
    }
    fn async_faults_possible(&self) -> bool {
        true
    }
    fn read(&self, address: u64, output: &mut [u8]) -> Result<(), MemoryError> {
        self.check_fault(address, output.len())?;
        self.memory.read(address, output)
    }
    fn write(&mut self, address: u64, bytes: &[u8]) -> Result<(), MemoryError> {
        self.check_fault(address, bytes.len())?;
        self.memory.write(address, bytes)
    }
    fn check(&self, address: u64, len: usize, access: Access) -> Result<(), MemoryError> {
        self.check_fault(address, len)?;
        self.memory.check(address, len, access)
    }
    fn check_translation(&self, address: u64) -> Result<(), MemoryError> {
        self.memory.check_translation(address)
    }
    fn fetch_u32(&self, address: u64) -> Result<u32, MemoryError> {
        self.memory.fetch_u32(address)
    }
    fn instruction_identity(&self) -> (u64, u64, u64) {
        self.memory.instruction_identity()
    }
    fn instruction_page_identity(&self, address: u64) -> Result<(u64, u64, u64), MemoryError> {
        self.memory.instruction_page_identity(address)
    }
    fn atomic_update<T>(
        &mut self,
        _: u64,
        _: usize,
        _: impl FnOnce(&mut [u8]) -> (T, bool),
    ) -> Result<T, MemoryError> {
        unreachable!("unexpected atomic access")
    }
    fn exclusive_read(&mut self, _: u64, _: &mut [u8]) -> Result<u128, MemoryError> {
        unreachable!("unexpected atomic access")
    }
    fn exclusive_write(&mut self, _: u64, _: &[u8], _: Option<u128>) -> Result<bool, MemoryError> {
        unreachable!("unexpected atomic access")
    }
}
