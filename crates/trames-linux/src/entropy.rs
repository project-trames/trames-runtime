// SPDX-License-Identifier: GPL-3.0-or-later
//! Hosted user copy for the common getrandom cursor. Keep only the
//! uncommitted fragment across a page wait, including its original bytes.
use trames_kernel::{entropy::Request, user_access::Failure};
use trames_memory::{CpuMemory, MemoryError, PageFault};
use trames_shared::prelude::*;
use trames_vfs::Errno;

pub(crate) struct Output {
    request: Request,
    bytes: Vec<u8>,
}
impl Output {
    pub(crate) fn new(args: [u64; 6], memory: &impl CpuMemory) -> Result<Self, Errno> {
        Ok(Self {
            request: Request::from_user(args, memory).map_err(Errno)?,
            bytes: Vec::new(),
        })
    }

    pub(crate) fn copied(&self) -> usize {
        self.request.copied()
    }

    pub(crate) fn progress(
        &mut self,
        memory: &mut impl CpuMemory,
    ) -> Result<Result<u64, Errno>, PageFault> {
        let bytes = &mut self.bytes;
        self.request
            .progress(|address, len| {
                if bytes.is_empty() {
                    bytes
                        .try_reserve_exact(len)
                        .map_err(|_| Failure::Error(12))?;
                    bytes.resize(len, 0);
                    crate::fill_entropy(bytes).map_err(|e| Failure::Error(e.0))?;
                }
                debug_assert_eq!(bytes.len(), len);
                match memory.write(address, bytes) {
                    Ok(()) => {
                        bytes.clear();
                        Ok(len)
                    }
                    Err(MemoryError::Pending(fault)) => Err(Failure::Page(fault)),
                    Err(_) => Err(Failure::Error(14)),
                }
            })
            .map(|r| r.map_err(Errno))
    }
}

pub fn getrandom(a: [u64; 6], memory: &mut impl CpuMemory) -> Result<u64, Errno> {
    let mut output = Output::new(a, memory)?;
    output
        .progress(memory)
        .unwrap_or_else(|_| match output.copied() {
            0 => Err(Errno(14)),
            n => Ok(n as u64),
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use trames_memory::{Memory, Permissions, PAGE_SIZE};

    #[test]
    fn multi_page_output_exceeds_one_megabyte_and_bounds_scratch() {
        const LENGTH: u64 = (1 << 20) + 37;
        let mut memory = Memory::new(2 << 20);
        memory
            .map(0x1000, LENGTH.next_multiple_of(PAGE_SIZE), Permissions::RW)
            .unwrap();
        let mut output = Output::new([0x1001, LENGTH, 1 << 32, 0, 0, 0], &memory).unwrap();
        assert_eq!(output.progress(&mut memory).unwrap(), Ok(LENGTH));
        assert!(output.bytes.capacity() <= PAGE_SIZE as usize);
        assert_ne!(
            memory.read_array::<32>(0x1001 + (1 << 20)).unwrap(),
            [0; 32]
        );
        assert_eq!(
            getrandom([0x1001, u64::MAX, 0, 0, 0, 0], &mut memory),
            Ok(LENGTH.next_multiple_of(PAGE_SIZE) - 1)
        );
    }

    #[test]
    fn entropy_uses_the_actual_user_address_space() {
        let mut memory = Memory::new(2 * PAGE_SIZE as usize);
        memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        memory.write(0x1000, &[0x55; 16]).unwrap();
        let mut x86 = trames_memory::X86_64UserMemory::new(&mut memory);
        for address in [0xab00_0000_0000_1000, 1 << 47] {
            for len in [0, 16] {
                assert_eq!(
                    getrandom([address, len, 0, 0, 0, 0], &mut x86),
                    Err(Errno(14))
                );
                assert_eq!(
                    getrandom([address, len, 6, 0, 0, 0], &mut x86),
                    Err(Errno(22))
                );
            }
        }
        assert_eq!(memory.read_array::<16>(0x1000).unwrap(), [0x55; 16]);
    }

    #[test]
    fn output_permissions_and_short_reads_across_a_fault() {
        let mut memory = Memory::new(2 * PAGE_SIZE as usize);
        memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        memory.write(0x1ff0, &[0x55; 16]).unwrap();
        assert_eq!(getrandom([0x1ff0, 32, 0, 0, 0, 0], &mut memory), Ok(16));
        assert_ne!(memory.read_array::<16>(0x1ff0).unwrap(), [0x55; 16]);
        assert_eq!(
            getrandom([u64::MAX, 1, 8, 0, 0, 0], &mut memory),
            Err(Errno(22))
        );
        memory.protect(0x1000, PAGE_SIZE, Permissions::R).unwrap();
        assert_eq!(
            getrandom([0x1000, 16, 0, 0, 0, 0], &mut memory),
            Err(Errno(14))
        );
        assert_eq!(
            getrandom([u64::MAX, 0, 0, 0, 0, 0], &mut memory),
            Err(Errno(14))
        );
        assert_eq!(getrandom([0, 0, 0, 0, 0, 0], &mut memory), Ok(0));
    }
}
