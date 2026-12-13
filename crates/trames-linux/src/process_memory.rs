// SPDX-License-Identifier: GPL-3.0-or-later
//! Hosted memory adapter for process_vm and ptrace word access.
use std::sync::Arc;
use trames_kernel::process_vm::Transfer;
use trames_memory::{CpuMemory, MemoryError, PageWait, PAGE_SIZE};
use trames_vfs::Errno;

pub fn process_vm_local(
    number: u32,
    args: [u64; 6],
    memory: &mut impl CpuMemory,
) -> Result<u64, Errno> {
    process_vm_transfer(number, args, memory, || Ok(()))
}

pub fn process_vm_transfer(
    number: u32,
    args: [u64; 6],
    memory: &mut impl CpuMemory,
    admit_local_mm: impl FnOnce() -> Result<(), Errno>,
) -> Result<u64, Errno> {
    let Some(transfer) = Transfer::import(number, args, |at, bytes| {
        memory.read(at, bytes).map_err(|_| Errno(14))
    })?
    else {
        return Ok(0);
    };
    admit_local_mm()?;
    let mut local = Local::new(transfer);
    match local.progress(memory) {
        Ok(result) => result,
        Err(_) => local.transfer.failure(Errno(14)),
    }
}

pub(crate) struct Local {
    transfer: Transfer,
    // Preserve exactly the source bytes accepted before a destination wait.
    saved: Option<Vec<u8>>,
}
impl Local {
    pub(crate) fn new(transfer: Transfer) -> Self {
        Self {
            transfer,
            saved: None,
        }
    }

    pub(crate) fn progress(
        &mut self,
        memory: &mut impl CpuMemory,
    ) -> Result<Result<u64, Errno>, Arc<PageWait>> {
        let mut buffer = [0; PAGE_SIZE as usize];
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
                } else if let Err(error) = memory.read(src, bytes) {
                    if let MemoryError::Pending(fault) = error {
                        return Err(fault.wait);
                    }
                    return Ok(self.transfer.failure(Errno(if word { 5 } else { 14 })));
                }
                bytes
            };
            if let Err(error) = memory.write(dst, bytes) {
                if let MemoryError::Pending(fault) = error {
                    if self.saved.is_none() {
                        self.saved = Some(bytes.to_vec());
                    }
                    return Err(fault.wait);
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

#[cfg(test)]
mod tests {
    use super::*;
    use trames_memory::{Memory, Permissions};
    #[cfg(feature = "guest-amd64")]
    #[test]
    fn invalid_amd64_local_ranges_fail_before_target_lookup() {
        use trames_execution::{GuestAbi, X86_64Abi};
        let mut m = Memory::default();
        m.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        m.write_array(0x1018, 8u64.to_le_bytes()).unwrap();
        for base in [X86_64Abi::ADDRESS_LIMIT - 4, 0xab00_0000_0000_1100] {
            m.write_array(0x1010, base.to_le_bytes()).unwrap();
            let mut user = trames_memory::X86_64UserMemory::new(&mut m);
            for number in [270, 271] {
                assert_eq!(
                    process_vm_transfer(number, [99, 0x1010, 1, 0x1010, 1, 0], &mut user, || Err(
                        Errno(3)
                    )),
                    Err(Errno(14))
                );
            }
        }
    }

    #[test]
    fn import_order_and_empty_vectors_do_not_require_a_target() {
        let mut m = Memory::default();
        m.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        m.write_array(0x1010, 0x1100u64.to_le_bytes()).unwrap();
        m.write_array(0x1018, 1u64.to_le_bytes()).unwrap();
        for (args, expected) in [
            ([99, 1, 1, 0, 0, 1], Err(Errno(22))),
            ([99, 0, 0, 0, 0, 0x400000000000], Err(Errno(22))),
            ([99, 0x1000, 1, 1, 1025, 0], Ok(0)),
            ([99, 1, 1, 0, 0, 0], Err(Errno(14))),
            ([99, 0x1010, 1, 0x1000, 1, 0], Ok(0)),
            ([99, 0x1010, 1, 1, 1025, 0], Err(Errno(22))),
        ] {
            for number in [270, 271] {
                assert_eq!(
                    process_vm_transfer(number, args, &mut m, || panic!(
                        "target lookup before vector import"
                    )),
                    expected
                );
            }
        }
        assert_eq!(
            process_vm_transfer(271, [99, 0x1010, 1, 0x1010, 1, 0], &mut m, || Err(Errno(3))),
            Err(Errno(3))
        );
    }

    #[test]
    fn scatter_gather_reverse_and_partial_page_fault_use_original_permissions() {
        let mut m = Memory::default();
        m.map(0x1000, 2 * PAGE_SIZE, Permissions::RW).unwrap();
        for (address, base, len) in [
            (0x1000, 0x1800u64, 3u64),
            (0x1010, 0x1900, 5),
            (0x1100, 0x2ffc, 8),
        ] {
            m.write_array(address, base.to_le_bytes()).unwrap();
            m.write_array(address + 8, len.to_le_bytes()).unwrap();
        }
        m.write(0x2ffc, b"abcd").unwrap();
        assert_eq!(
            process_vm_local(270, [1, 0x1000, 2, 0x1100, 1, 0], &mut m),
            Ok(4)
        );
        assert_eq!(m.read_array::<3>(0x1800).unwrap(), *b"abc");
        assert_eq!(m.read_array::<1>(0x1900).unwrap(), *b"d");
        m.write_array(0x1108, 4u64.to_le_bytes()).unwrap();
        m.write(0x1800, b"xyz").unwrap();
        assert_eq!(
            process_vm_local(271, [1, 0x1000, 2, 0x1100, 1, 0], &mut m),
            Ok(4)
        );
        assert_eq!(m.read_array::<4>(0x2ffc).unwrap(), *b"xyzd");
        m.protect(0x2000, PAGE_SIZE, Permissions::NONE).unwrap();
        assert_eq!(
            process_vm_local(270, [1, 0x1000, 2, 0x1100, 1, 0], &mut m),
            Err(Errno(14))
        );
        assert_eq!(
            process_vm_local(270, [1, 0, 1025, 0, 0, 0], &mut m),
            Err(Errno(22))
        );
        assert_eq!(process_vm_local(270, [1, 0, 0, 0, 1, 0], &mut m), Ok(0));
        assert_eq!(
            process_vm_local(270, [1, 0, 0, 0, 0, 1], &mut m),
            Err(Errno(22))
        );
    }
}
