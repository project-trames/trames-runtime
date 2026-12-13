// SPDX-License-Identifier: GPL-3.0-or-later
//! Hosted memory adapter for process_vm and ptrace word access.
use trames_kernel::process_vm::Transfer;
use trames_memory::{CpuMemory, PAGE_SIZE};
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
    let Some(transfer) = import(number, args, memory)? else {
        return Ok(0);
    };
    admit_local_mm()?;
    copy_local(transfer, memory)
}

pub(crate) fn import(
    number: u32,
    args: [u64; 6],
    memory: &impl CpuMemory,
) -> Result<Option<Transfer>, Errno> {
    Transfer::import(number, args, |address| {
        memory.read_array(address).map_err(|_| Errno(14))
    })
}

pub(crate) fn copy_local(
    mut transfer: Transfer,
    memory: &mut impl CpuMemory,
) -> Result<u64, Errno> {
    let mut buffer = [0; PAGE_SIZE as usize];
    loop {
        let part = match transfer.span(buffer.len(), true) {
            Ok(Some(part)) => part,
            Ok(None) => return Ok(transfer.copied()),
            Err(error) => return transfer.failure(error),
        };
        if transfer.word() {
            if transfer.write() {
                memory
                    .write_array(part.remote, part.local.to_le_bytes())
                    .map_err(|_| Errno(5))?;
            } else {
                let word = memory.read_array::<8>(part.remote).map_err(|_| Errno(5))?;
                memory
                    .write_array(part.local, word)
                    .map_err(|_| Errno(14))?;
            }
            return Ok(0);
        }
        let (src, dst) = if transfer.write() {
            (part.local, part.remote)
        } else {
            (part.remote, part.local)
        };
        if memory.read(src, &mut buffer[..part.len]).is_err()
            || memory.write(dst, &buffer[..part.len]).is_err()
        {
            return transfer.failure(Errno(14));
        }
        if let Some(n) = transfer.accept(part, part.len)? {
            return Ok(n);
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
