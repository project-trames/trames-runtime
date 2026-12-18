// SPDX-License-Identifier: GPL-3.0-or-later
use trames_memory::{Access, CpuMemory, MemoryError};

pub trait Buffers {
    fn read(&self, address: u64, out: &mut [u8]) -> Result<(), MemoryError>;
    fn write(&mut self, address: u64, bytes: &[u8]) -> Result<(), MemoryError>;
    fn check(&self, address: u64, len: usize, access: Access) -> Result<(), MemoryError>;
}
impl<M: CpuMemory> Buffers for M {
    fn read(&self, address: u64, out: &mut [u8]) -> Result<(), MemoryError> {
        CpuMemory::read(self, address, out)
    }
    fn write(&mut self, address: u64, bytes: &[u8]) -> Result<(), MemoryError> {
        CpuMemory::write(self, address, bytes)
    }
    fn check(&self, address: u64, len: usize, access: Access) -> Result<(), MemoryError> {
        CpuMemory::check(self, address, len, access)
    }
}
