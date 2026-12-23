// SPDX-License-Identifier: GPL-3.0-or-later
//! Resumable user transfers. A completed page fragment is never repeated.
//! Only the byte cursor and owned data survive suspension.
#[cfg(test)]
pub(crate) mod faults;
mod inputs;
pub use inputs::InputError;
pub(crate) use inputs::{Inputs, Source};
pub(crate) use trames_memory::PAGE_SIZE;

/// A failed fragment can suspend with an owned page dependency, or fail
/// permanently. The deployment applies its original ABI and access rules.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Failure<F> {
    Page(F),
    Error(u32),
}
pub trait UserMemory {
    type Fault;
    fn load(&mut self, address: u64, bytes: &mut [u8]) -> Result<(), Failure<Self::Fault>>;
    fn store(&mut self, address: u64, bytes: &[u8]) -> Result<(), Failure<Self::Fault>>;
}

/// Use the same address and
/// owned buffer on retry. The cursor resets after a successful transfer.
#[derive(Default)]
pub struct Cursor(usize);
impl Cursor {
    fn transfer<F>(
        &mut self,
        address: u64,
        len: usize,
        mut part: impl FnMut(u64, core::ops::Range<usize>) -> Result<(), Failure<F>>,
    ) -> Result<(), Failure<F>> {
        while self.0 < len {
            let start = self.0;
            let at = address
                .checked_add(start as u64)
                .ok_or(Failure::Error(14))?;
            let end = len.min(start + (PAGE_SIZE - at % PAGE_SIZE) as usize);
            part(at, start..end)?;
            self.0 = end;
        }
        self.0 = 0;
        Ok(())
    }
    pub(crate) fn load<M: UserMemory>(
        &mut self,
        memory: &mut M,
        address: u64,
        bytes: &mut [u8],
    ) -> Result<(), Failure<M::Fault>> {
        self.load_with(address, bytes, |at, part| memory.load(at, part))
    }
    pub(crate) fn load_with<F>(
        &mut self,
        address: u64,
        bytes: &mut [u8],
        mut read: impl FnMut(u64, &mut [u8]) -> Result<(), Failure<F>>,
    ) -> Result<(), Failure<F>> {
        self.transfer(address, bytes.len(), |at, range| {
            read(at, &mut bytes[range])
        })
    }
    pub(crate) fn store<M: UserMemory>(
        &mut self,
        memory: &mut M,
        address: u64,
        bytes: &[u8],
    ) -> Result<(), Failure<M::Fault>> {
        self.store_with(address, bytes, |at, part| memory.store(at, part))
    }
    pub(crate) fn store_with<F>(
        &mut self,
        address: u64,
        bytes: &[u8],
        mut write: impl FnMut(u64, &[u8]) -> Result<(), Failure<F>>,
    ) -> Result<(), Failure<F>> {
        self.transfer(address, bytes.len(), |at, range| write(at, &bytes[range]))
    }
}
enum ResultBytes<const N: usize> {
    Inline([u8; N]),
    Owned(alloc::boxed::Box<[u8]>),
}
/// A single frozen result. Scalar stores stay indivisible at the memory API
/// boundary. Structure copies resume at the first unfinished page fragment.
pub struct WriteBack<const N: usize> {
    address: u64,
    bytes: ResultBytes<N>,
    len: usize,
    scalar: bool,
    cursor: Cursor,
}
impl<const N: usize> Default for WriteBack<N> {
    fn default() -> Self {
        Self {
            address: 0,
            bytes: ResultBytes::Inline([0; N]),
            len: 0,
            scalar: false,
            cursor: Cursor::default(),
        }
    }
}
impl<const N: usize> WriteBack<N> {
    pub fn record(&mut self, address: u64, bytes: &[u8]) {
        self.reserve(address, bytes.len()).copy_from_slice(bytes);
    }
    pub(crate) fn reserve(&mut self, address: u64, len: usize) -> &mut [u8] {
        assert_eq!(self.len, 0);
        self.address = address;
        self.len = len;
        self.scalar = false;
        if len > N {
            self.bytes = ResultBytes::Owned(alloc::vec![0; len].into());
        }
        match &mut self.bytes {
            ResultBytes::Inline(buffer) => &mut buffer[..len],
            ResultBytes::Owned(buffer) => &mut buffer[..len],
        }
    }
    pub fn scalar(&mut self, address: u64, bytes: &[u8]) {
        self.record(address, bytes);
        self.scalar = true;
    }
    pub fn progress<M: UserMemory>(&mut self, memory: &mut M) -> Result<(), Failure<M::Fault>> {
        if self.len == 0 {
            return Ok(());
        }
        let bytes = match &self.bytes {
            ResultBytes::Inline(buffer) => &buffer[..self.len],
            ResultBytes::Owned(buffer) => &buffer[..self.len],
        };
        if self.scalar {
            memory.store(self.address, bytes)?
        } else {
            self.cursor.store(memory, self.address, bytes)?
        }
        self.len = 0;
        Ok(())
    }
}
pub(crate) use memory::View;
mod memory {
    use super::*;
    use trames_memory::{CpuMemory, MemoryError, PageFault};
    pub(crate) struct View<'a, M>(pub(crate) &'a mut M);
    impl Cursor {
        /// Keep the same user address and owned record across a page wait.
        pub fn copy_from(
            &mut self,
            memory: &mut impl CpuMemory,
            address: u64,
            record: &mut [u8],
        ) -> Result<(), Failure<PageFault>> {
            self.load(&mut View(memory), address, record)
        }
        /// Resume the original result, including a prefix already copied out.
        pub fn copy_to(
            &mut self,
            memory: &mut impl CpuMemory,
            address: u64,
            record: &[u8],
        ) -> Result<(), Failure<PageFault>> {
            self.store(&mut View(memory), address, record)
        }
    }
    fn access(error: MemoryError) -> Failure<PageFault> {
        match error {
            MemoryError::Pending(fault) => Failure::Page(fault),
            _ => Failure::Error(14),
        }
    }
    impl<M: CpuMemory> UserMemory for View<'_, M> {
        type Fault = PageFault;
        fn load(&mut self, address: u64, bytes: &mut [u8]) -> Result<(), Failure<PageFault>> {
            self.0.read(address, bytes).map_err(access)
        }
        fn store(&mut self, address: u64, bytes: &[u8]) -> Result<(), Failure<PageFault>> {
            self.0.write(address, bytes).map_err(access)
        }
    }
}
