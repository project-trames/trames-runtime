// SPDX-License-Identifier: GPL-3.0-or-later
use super::tests::{call, error, memory};
use super::*;
use trames_execution::GuestAbi;
use trames_memory::{Permissions, UserAbi, PAGE_SIZE};
const HIGH: u64 = 1 << 47;
const TAG: u64 = 0xab00_0000_0000_1000;
fn mapped_high(m: &mut Memory) {
    m.map(HIGH, 2 * PAGE_SIZE, Permissions::RW).unwrap();
    m.write(HIGH, &[0x5a; 512]).unwrap();
}
#[test]
fn tagged_and_high_paths_are_rejected_before_filesystem_effects() {
    let mut linux = Linux::new(0);
    let mut m = memory();
    mapped_high(&mut m);
    m.write(0x1000, b"/should-not-exist\0").unwrap();
    m.write(HIGH, b"/high-must-not-exist\0").unwrap();
    for address in [TAG, HIGH, u64::MAX] {
        assert_eq!(
            call(&mut linux, &mut m, 2, [address, 0x242, 0o600, 0, 0, 0]),
            error(14)
        );
    }
    assert!(linux.vfs.stat_at(-100, b"/should-not-exist").is_err());
    assert!(linux.vfs.stat_at(-100, b"/high-must-not-exist").is_err());
    assert_eq!(
        call(&mut linux, &mut m, 2, [0x1000, 0x242, 0o600, 0, 0, 0]),
        3
    );
}
#[test]
fn scalar_and_vector_faults_keep_file_offsets_and_contents_unchanged() {
    let mut linux = Linux::new(0);
    let mut m = memory();
    mapped_high(&mut m);
    linux
        .vfs
        .import_file(b"/data", b"original".to_vec())
        .unwrap();
    let fd = linux.vfs.open_at(-100, b"/data", 2, 0).unwrap() as u64;
    for bad in [TAG, HIGH] {
        assert_eq!(
            call(&mut linux, &mut m, 0, [fd, bad, 4, 0, 0, 0]),
            error(14)
        );
        assert_eq!(
            call(&mut linux, &mut m, 1, [fd, bad, 4, 0, 0, 0]),
            error(14)
        );
        assert_eq!(linux.vfs.seek(fd as u32, 0, 1).unwrap(), 0);
        m.write_array(0x1100, bad.to_le_bytes()).unwrap();
        m.write_array(0x1108, 4u64.to_le_bytes()).unwrap();
        assert_eq!(
            call(&mut linux, &mut m, 19, [fd, 0x1100, 1, 0, 0, 0]),
            error(14)
        );
        assert_eq!(
            call(&mut linux, &mut m, 20, [fd, 0x1100, 1, 0, 0, 0]),
            error(14)
        );
        assert_eq!(linux.vfs.seek(fd as u32, 0, 1).unwrap(), 0);
    }
    assert_eq!(call(&mut linux, &mut m, 17, [fd, 0x1200, 8, 0, 0, 0]), 8);
    assert_eq!(m.read_array::<8>(0x1200).unwrap(), *b"original");
    assert_eq!(
        call(&mut linux, &mut m, 19, [fd, HIGH, 1, 0, 0, 0]),
        error(14)
    );
}
#[test]
fn metadata_time_entropy_and_pipe_outputs_cannot_alias_a_low_or_high_mapping() {
    let mut linux = Linux::new(0);
    let mut m = memory();
    mapped_high(&mut m);
    linux.vfs.import_file(b"/f", b"data".to_vec()).unwrap();
    let fd = linux.vfs.open_at(-100, b"/f", 0, 0).unwrap() as u64;
    m.write(0x1000, &[0x5a; 512]).unwrap();
    for bad in [TAG, HIGH] {
        for (number, args) in [
            (5, [fd, bad, 0, 0, 0, 0]),
            (201, [bad, 0, 0, 0, 0, 0]),
            (96, [bad, 0, 0, 0, 0, 0]),
            (228, [0, bad, 0, 0, 0, 0]),
            (318, [bad, 8, 0, 0, 0, 0]),
            (293, [bad, 0, 0, 0, 0, 0]),
        ] {
            assert_eq!(
                call(&mut linux, &mut m, number, args),
                error(14),
                "syscall {number}"
            );
        }
    }
    assert_eq!(m.read_array::<512>(0x1000).unwrap(), [0x5a; 512]);
    assert_eq!(m.read_array::<512>(HIGH).unwrap(), [0x5a; 512]);
    assert_eq!(call(&mut linux, &mut m, 293, [0x1000, 0, 0, 0, 0, 0]), 0);
    assert_eq!(m.read_array::<8>(0x1000).unwrap(), [4, 0, 0, 0, 5, 0, 0, 0]);
}
#[test]
fn directory_fault_preserves_cursor_and_truncate_cannot_use_a_tagged_path() {
    let mut linux = Linux::new(0);
    let mut m = memory();
    mapped_high(&mut m);
    linux.vfs.import_file(b"/file", b"KEEP".to_vec()).unwrap();
    m.write(0x1000, b"/file\0").unwrap();
    assert_eq!(
        call(&mut linux, &mut m, 76, [TAG, 0, 0, 0, 0, 0]),
        error(14)
    );
    let fd = linux.vfs.open_at(-100, b"/", 0, 0).unwrap() as u64;
    assert_eq!(
        call(&mut linux, &mut m, 217, [fd, HIGH, 512, 0, 0, 0]),
        error(14)
    );
    let actual = call(&mut linux, &mut m, 217, [fd, 0x1200, 512, 0, 0, 0]);
    let other = linux.vfs.open_at(-100, b"/", 0, 0).unwrap() as u64;
    let expected = call(&mut linux, &mut m, 217, [other, 0x1600, 512, 0, 0, 0]);
    assert_eq!(actual, expected);
    assert_eq!(
        m.read_array::<512>(0x1200).unwrap(),
        m.read_array::<512>(0x1600).unwrap()
    );
    let file = linux.vfs.open_at(-100, b"/file", 0, 0).unwrap();
    assert_eq!(linux.vfs.read(file, 4).unwrap(), b"KEEP");
}
#[test]
fn ordinary_mapping_faults_keep_the_original_short_read_semantics() {
    let mut linux = Linux::new(0);
    let mut m = memory();
    m.unmap(0x2000, PAGE_SIZE).unwrap();
    linux.vfs.import_file(b"/long", vec![31; 64]).unwrap();
    let fd = linux.vfs.open_at(-100, b"/long", 0, 0).unwrap() as u64;
    assert_eq!(call(&mut linux, &mut m, 0, [fd, 0x1ff0, 32, 0, 0, 0]), 16);
    assert_eq!(m.read_array::<16>(0x1ff0).unwrap(), [31; 16]);
    assert_eq!(linux.vfs.seek(fd as u32, 0, 1).unwrap(), 16);
    let edge = X86_64Abi::ADDRESS_LIMIT - PAGE_SIZE;
    m.map(edge, PAGE_SIZE, Permissions::RW).unwrap();
    assert_eq!(
        call(
            &mut linux,
            &mut m,
            0,
            [fd, edge + PAGE_SIZE - 4, 8, 0, 0, 0]
        ),
        error(14)
    );
    assert_eq!(linux.vfs.seek(fd as u32, 0, 1).unwrap(), 16);
}
#[test]
fn arm_path_keeps_its_existing_tag_semantics() {
    let mut m = memory();
    m.write(0x1000, b"/arm\0").unwrap();
    assert_eq!(
        Aarch64Abi::with_user(&mut m, |memory| Linux::path(memory, TAG)),
        Ok(b"/arm".to_vec())
    );
}

struct AsyncMemory(Memory);
impl trames_memory::CpuMemory for AsyncMemory {
    fn async_faults_possible(&self) -> bool {
        true
    }
    fn mapped_at_or_after(&self, a: u64) -> bool {
        self.0.mapped_at_or_after(a)
    }
    fn read(&self, a: u64, out: &mut [u8]) -> Result<(), trames_memory::MemoryError> {
        self.0.read(a, out)
    }
    fn write(&mut self, a: u64, bytes: &[u8]) -> Result<(), trames_memory::MemoryError> {
        self.0.write(a, bytes)
    }
    fn check(
        &self,
        a: u64,
        n: usize,
        access: trames_memory::Access,
    ) -> Result<(), trames_memory::MemoryError> {
        self.0.check(a, n, access)
    }
    fn check_translation(&self, a: u64) -> Result<(), trames_memory::MemoryError> {
        self.0.check_translation(a)
    }
    fn fetch_u32(&self, a: u64) -> Result<u32, trames_memory::MemoryError> {
        self.0.fetch_u32(a)
    }
    fn instruction_identity(&self) -> (u64, u64, u64) {
        self.0.instruction_identity()
    }
    fn instruction_page_identity(
        &self,
        a: u64,
    ) -> Result<(u64, u64, u64), trames_memory::MemoryError> {
        self.0.instruction_page_identity(a)
    }
    fn atomic_update<T>(
        &mut self,
        a: u64,
        n: usize,
        operation: impl FnOnce(&mut [u8]) -> (T, bool),
    ) -> Result<T, trames_memory::MemoryError> {
        trames_memory::CpuMemory::atomic_update(&mut self.0, a, n, operation)
    }
    fn exclusive_read(
        &mut self,
        a: u64,
        out: &mut [u8],
    ) -> Result<u128, trames_memory::MemoryError> {
        trames_memory::CpuMemory::exclusive_read(&mut self.0, a, out)
    }
    fn exclusive_write(
        &mut self,
        a: u64,
        bytes: &[u8],
        token: Option<u128>,
    ) -> Result<bool, trames_memory::MemoryError> {
        trames_memory::CpuMemory::exclusive_write(&mut self.0, a, bytes, token)
    }
}
#[test]
fn async_address_admission_rejects_before_consuming_a_pipe_payload() {
    let mut linux = Linux::new(0);
    let mut m = memory();
    mapped_high(&mut m);
    assert_eq!(call(&mut linux, &mut m, 293, [0x1000, 0, 0, 0, 0, 0]), 0);
    let fds = m.read_array::<8>(0x1000).unwrap();
    let read = u32::from_le_bytes(fds[..4].try_into().unwrap());
    let write = u32::from_le_bytes(fds[4..].try_into().unwrap());
    linux.vfs.write(write, b"PIPE").unwrap();
    let mut asynchronous = AsyncMemory(m);
    X86_64Abi::with_user(&mut asynchronous, |view| {
        assert_eq!(
            linux.read(
                [read as u64, HIGH, 4, 0, 0, 0],
                view,
                &mut crate::CapturedOutput::default()
            ),
            Err(Errno(14))
        );
        assert_eq!(
            linux.read(
                [read as u64, 0x1100, 4, 0, 0, 0],
                view,
                &mut crate::CapturedOutput::default()
            ),
            Ok(4)
        );
    });
    assert_eq!(asynchronous.0.read_array::<4>(0x1100).unwrap(), *b"PIPE");
}

#[test]
fn path_metadata_readlink_and_error_order_use_the_same_qualified_access() {
    let mut linux = Linux::new(0);
    let mut m = memory();
    mapped_high(&mut m);
    linux.vfs.import_file(b"/file", b"data".to_vec()).unwrap();
    linux.vfs.symlink_at(b"/file", -100, b"/link").unwrap();
    let fd = linux.vfs.open_at(-100, b"/file", 2, 0).unwrap() as u64;
    m.write(0x1000, b"/file\0").unwrap();
    m.write(0x1100, b"/link\0").unwrap();
    for bad in [TAG, HIGH] {
        for (number, args) in [
            (4, [0x1000, bad, 0, 0, 0, 0]),
            (6, [0x1100, bad, 0, 0, 0, 0]),
            (262, [(-100i64) as u64, 0x1000, bad, 0, 0, 0]),
            (89, [0x1100, bad, 16, 0, 0, 0]),
            (267, [(-100i64) as u64, 0x1100, bad, 16, 0, 0]),
            (21, [bad, 0, 0, 0, 0, 0]),
            (17, [fd, bad, 4, 0, 0, 0]),
            (18, [fd, bad, 4, 0, 0, 0]),
        ] {
            assert_eq!(
                call(&mut linux, &mut m, number, args),
                error(14),
                "syscall {number}"
            );
        }
        assert_eq!(
            call(&mut linux, &mut m, 0, [u64::MAX, bad, 1, 0, 0, 0]),
            error(9)
        );
        assert_eq!(
            call(&mut linux, &mut m, 5, [u64::MAX, bad, 0, 0, 0, 0]),
            error(9)
        );
        assert_eq!(
            call(&mut linux, &mut m, 228, [99, bad, 0, 0, 0, 0]),
            error(22)
        );
        assert_eq!(
            call(&mut linux, &mut m, 318, [bad, 1, 8, 0, 0, 0]),
            error(22)
        );
    }
    assert_eq!(m.read_array::<6>(0x1000).unwrap(), *b"/file\0");
}
