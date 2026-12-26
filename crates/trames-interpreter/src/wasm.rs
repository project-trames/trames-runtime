// SPDX-License-Identifier: GPL-3.0-or-later
//! Single-worker embedding of the instruction stepper. No cached page loans,
//! host worker stacks or native callbacks cross the WebAssembly boundary.
#[path = "../../trames-memory/src/atomic.rs"]
mod atomic;
pub use atomic::AtomicOp;
pub use trames_execution::{elf::PAGE_SIZE, memory::Access};

#[derive(Debug)]
pub enum MemoryError {
    Alignment(u64),
    Unmapped(u64),
    Permission(u64, Access),
}
#[derive(Debug)]
pub enum CpuFault {
    Memory {
        pc: u64,
        error: MemoryError,
    },
    Instruction {
        pc: u64,
        instruction: u32,
    },
    Trap {
        pc: u64,
        instruction: u32,
        signal: u32,
        code: i32,
    },
}

#[link(wasm_import_module = "env")]
extern "C" {
    fn monotonic_ms() -> f64;
    fn random_fill(out: *mut u8, len: usize) -> i32;
}
pub fn ticks() -> u64 {
    // SAFETY: read-only, synchronous clock import from the embedding worker.
    (unsafe { monotonic_ms() } * 1_000_000.0) as u64
}
pub fn random(bytes: &mut [u8]) -> bool {
    // SAFETY: the embedding writes at most len bytes before returning.
    unsafe { random_fill(bytes.as_mut_ptr(), bytes.len()) != 0 }
}

/// No concurrent writers. A task has exclusive use of its address space
/// until step returns. Writes change the exclusive monitor's revision.
pub trait CpuMemory {
    fn check(&self, addr: u64, n: usize, access: Access) -> Result<(), MemoryError>;
    fn check_translation(&self, addr: u64) -> Result<(), MemoryError>;
    fn fetch_u32(&self, addr: u64) -> Result<u32, MemoryError>;
    fn read(&self, addr: u64, out: &mut [u8]) -> Result<(), MemoryError>;
    fn write(&mut self, addr: u64, bytes: &[u8]) -> Result<(), MemoryError>;
    fn revision(&self) -> u64;
    fn fence(&self, _: std::sync::atomic::Ordering) {}
    fn invalidate_instruction_cache(&mut self) {}
    fn read_array<const N: usize>(&self, addr: u64) -> Result<[u8; N], MemoryError> {
        let mut data = [0; N];
        self.read(addr, &mut data)?;
        Ok(data)
    }
    fn write_array<const N: usize>(
        &mut self,
        addr: u64,
        bytes: [u8; N],
    ) -> Result<(), MemoryError> {
        self.write(addr, &bytes)
    }
    fn exclusive_read(&mut self, addr: u64, out: &mut [u8]) -> Result<u128, MemoryError> {
        self.read(addr, out)?;
        Ok(self.revision() as u128)
    }
    fn exclusive_write(
        &mut self,
        addr: u64,
        bytes: &[u8],
        token: Option<u128>,
    ) -> Result<bool, MemoryError> {
        if token != Some(self.revision() as u128) {
            return Ok(false);
        }
        self.write(addr, bytes)?;
        Ok(true)
    }
    fn atomic_op(&mut self, addr: u64, n: usize, op: AtomicOp) -> Result<u128, MemoryError> {
        self.check(addr, n, Access::Write)?;
        let mut bytes = [0; 16];
        self.read(addr, &mut bytes[..n])?;
        let old = u128::from_le_bytes(bytes);
        let (new, write) = op.apply(old, n);
        if write {
            self.write(addr, &new.to_le_bytes()[..n])?;
        }
        Ok(old)
    }
}
