// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use trames_memory::{Memory, MemoryError, PageWait, Permissions};
use trames_vfs::Pty;

// Independent waits allow a readable input page to fault only on copyout,
// as with a private file mapping that needs write/COW preparation.
pub(super) struct Gate {
    pub(super) memory: Memory,
    pub(super) read_wait: Arc<PageWait>,
    pub(super) write_wait: Arc<PageWait>,
    pub(super) check_wait: Option<Arc<PageWait>>,
    pub(super) probe: Option<Arc<Pty>>,
}
impl Gate {
    pub(super) fn new(read: bool, write: bool) -> Self {
        let mut memory = Memory::default();
        memory.map(0x1000, 0x5000, Permissions::RW).unwrap();
        let gate = Self {
            memory,
            read_wait: Arc::default(),
            write_wait: Arc::default(),
            check_wait: None,
            probe: None,
        };
        if !read {
            gate.read_wait.finish();
        }
        if !write {
            gate.write_wait.finish();
        }
        gate
    }
    fn fault(&self, address: u64, length: usize, wait: &Arc<PageWait>) -> Result<(), MemoryError> {
        if !wait.ready() && address < 0x4000 && address.saturating_add(length as u64) > 0x3000 {
            Err(wait.fault(address.max(0x3000)))
        } else {
            Ok(())
        }
    }
}
impl CpuMemory for Gate {
    fn mapped_at_or_after(&self, address: u64) -> bool {
        self.memory.mapped_at_or_after(address)
    }
    fn async_faults_possible(&self) -> bool {
        true
    }
    fn read(&self, address: u64, bytes: &mut [u8]) -> Result<(), MemoryError> {
        self.fault(address, bytes.len(), &self.read_wait)?;
        self.memory.read(address, bytes)
    }
    fn write(&mut self, address: u64, bytes: &[u8]) -> Result<(), MemoryError> {
        if let Some(pair) = self.probe.take() {
            pair.terminal.borrow_mut().window = [9; 8];
        }
        self.fault(address, bytes.len(), &self.write_wait)?;
        self.memory.write(address, bytes)
    }
    fn check(&self, address: u64, length: usize, access: Access) -> Result<(), MemoryError> {
        if let Some(wait) = &self.check_wait {
            self.fault(address, length, wait)?;
        }
        self.memory.check(address, length, access)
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
        unreachable!("copy test")
    }
    fn exclusive_read(&mut self, _: u64, _: &mut [u8]) -> Result<u128, MemoryError> {
        unreachable!("copy test")
    }
    fn exclusive_write(&mut self, _: u64, _: &[u8], _: Option<u128>) -> Result<bool, MemoryError> {
        unreachable!("copy test")
    }
}
#[track_caller]
pub(super) fn page_block(attempt: IoAttempt) -> PendingIo {
    match attempt {
        IoAttempt::Blocked(p) => p,
        IoAttempt::Complete(r) => panic!("unexpected completion {r:?}"),
        IoAttempt::SocketCheckpoint(_) => panic!("socket checkpoint"),
        IoAttempt::ByteCheckpoint(_) => panic!("byte checkpoint"),
        _ => panic!("expected page wait"),
    }
}
