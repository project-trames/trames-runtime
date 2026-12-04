// SPDX-License-Identifier: GPL-3.0-or-later
use super::tests::{call, error, memory};
use super::*;
use trames_execution::GuestAbi;
use trames_memory::{Access, PAGE_SIZE};
fn map(linux: &mut Linux, m: &mut Memory, address: u64, len: u64, prot: u64, flags: u64) -> u64 {
    call(linux, m, 9, [address, len, prot, flags, u64::MAX, 0])
}
#[test]
fn anonymous_mapping_protection_and_proc_permissions_follow_x86_paging() {
    let mut linux = Linux::new(0);
    let mut m = memory();
    let p = map(&mut linux, &mut m, 0, PAGE_SIZE + 1, 2, 0x22);
    assert!(p < (1 << 47));
    m.write(p, b"hello").unwrap();
    assert_eq!(m.read_array::<5>(p).unwrap(), *b"hello");
    assert_eq!(
        call(&mut linux, &mut m, 10, [p, 2 * PAGE_SIZE, 4, 0, 0, 0]),
        0
    );
    assert!(m.check(p, 1, Access::Read).is_ok());
    assert!(m.check(p, 1, Access::Execute).is_ok());
    assert!(m.write(p, b"no").is_err());
    let maps = String::from_utf8(m.memory_report().maps().to_vec()).unwrap();
    assert!(maps.contains("--xp"), "{maps}");
    assert_eq!(call(&mut linux, &mut m, 10, [p, PAGE_SIZE, 0, 0, 0, 0]), 0);
    assert!(m.read_array::<1>(p).is_err());
    assert!(m.check(p, 1, Access::Execute).is_err());
    assert_eq!(
        call(&mut linux, &mut m, 11, [p, 2 * PAGE_SIZE, 0, 0, 0, 0]),
        0
    );
    assert!(m.is_free(p, 2 * PAGE_SIZE));
    assert_eq!(call(&mut linux, &mut m, 11, [p, 0, 0, 0, 0, 0]), error(22));
}
#[test]
fn fixed_replace_noreplace_and_invalid_requests_keep_original_bytes() {
    let mut linux = Linux::new(0);
    let mut m = memory();
    m.write(0x1000, b"KEEP").unwrap();
    assert_eq!(
        map(&mut linux, &mut m, 0x1000, PAGE_SIZE, 3, 0x100022),
        error(17)
    );
    assert_eq!(m.read_array::<4>(0x1000).unwrap(), *b"KEEP");
    assert_eq!(
        map(&mut linux, &mut m, 0x1001, PAGE_SIZE, 3, 0x32),
        error(22)
    );
    assert_eq!(
        map(&mut linux, &mut m, 0x1000, PAGE_SIZE, 8, 0x32),
        error(22)
    );
    assert_eq!(
        call(&mut linux, &mut m, 9, [0x1000, PAGE_SIZE, 3, 0x32, 0, 1]),
        error(22)
    );
    assert_eq!(m.read_array::<4>(0x1000).unwrap(), *b"KEEP");
    assert_eq!(map(&mut linux, &mut m, 0x1000, PAGE_SIZE, 3, 0x32), 0x1000);
    assert_eq!(m.read_u64(0x1000).unwrap(), 0);
}
#[test]
fn map32_hints_and_fixed_ignore_rule_stay_in_the_requested_address_domain() {
    let mut linux = Linux::new(0);
    let mut m = memory();
    let p = map(&mut linux, &mut m, 1 << 40, PAGE_SIZE, 3, 0x62);
    assert!(((1u64 << 30)..(1u64 << 31)).contains(&p));
    // Native MAP_32BIT rounds hints up and accepts free hints below its search base.
    assert_eq!(
        map(&mut linux, &mut m, 0x20001, PAGE_SIZE, 3, 0x62),
        0x21000
    );
    assert_eq!(
        map(&mut linux, &mut m, 1 << 32, PAGE_SIZE, 3, 0x72),
        1 << 32
    );
    assert_eq!(
        map(&mut linux, &mut m, 1 << 33, PAGE_SIZE, 3, 0x100062),
        1 << 33
    );
    assert_eq!(map(&mut linux, &mut m, 0, 1 << 32, 0, 0x62), error(12));
}
#[test]
fn invalid_and_tagged_mapping_addresses_never_alias_arm_low_mappings() {
    let mut linux = Linux::new(0);
    let mut m = memory();
    m.write(0x1000, b"KEEP").unwrap();
    let tag = 0xab00_0000_0000_1000;
    assert_eq!(
        call(&mut linux, &mut m, 10, [tag, PAGE_SIZE, 0, 0, 0, 0]),
        error(12)
    );
    assert_eq!(
        call(&mut linux, &mut m, 11, [tag, PAGE_SIZE, 0, 0, 0, 0]),
        error(22)
    );
    assert_eq!(
        call(&mut linux, &mut m, 25, [tag, PAGE_SIZE, PAGE_SIZE, 0, 0, 0]),
        error(22)
    );
    assert_eq!(map(&mut linux, &mut m, tag, PAGE_SIZE, 3, 0x32), error(12));
    assert_eq!(m.read_array::<4>(0x1000).unwrap(), *b"KEEP");
    let end = X86_64Abi::ADDRESS_LIMIT;
    assert_eq!(map(&mut linux, &mut m, end, PAGE_SIZE, 3, 0x32), error(12));
    assert_eq!(
        map(&mut linux, &mut m, end - PAGE_SIZE, 2 * PAGE_SIZE, 3, 0x32),
        error(12)
    );
    assert_eq!(
        map(&mut linux, &mut m, end - PAGE_SIZE, PAGE_SIZE, 3, 0x32),
        end - PAGE_SIZE
    );
    let hint = map(&mut linux, &mut m, 1 << 47, PAGE_SIZE, 3, 0x22);
    assert!(hint < end);
}
#[test]
fn program_break_grows_shrinks_and_keeps_the_original_on_rejection() {
    let mut linux = Linux::new(0x400000);
    let mut m = memory();
    assert_eq!(call(&mut linux, &mut m, 12, [0; 6]), 0x400000);
    assert_eq!(
        call(&mut linux, &mut m, 12, [0x402001, 0, 0, 0, 0, 0]),
        0x402001
    );
    m.write(0x402000, b"ok").unwrap();
    for invalid in [0x300000, X86_64Abi::ADDRESS_LIMIT, u64::MAX] {
        assert_eq!(
            call(&mut linux, &mut m, 12, [invalid, 0, 0, 0, 0, 0]),
            0x402001
        );
        assert_eq!(m.read_array::<2>(0x402000).unwrap(), *b"ok");
    }
    assert_eq!(
        call(&mut linux, &mut m, 12, [0x401000, 0, 0, 0, 0, 0]),
        0x401000
    );
    assert!(m.is_free(0x401000, 2 * PAGE_SIZE));
}
#[test]
fn file_mapping_offsets_private_cow_and_shared_aliases_use_original_vfs_backing() {
    let mut linux = Linux::new(0);
    let mut m = memory();
    linux
        .vfs
        .import_file(b"/map", vec![7; 3 * PAGE_SIZE as usize])
        .unwrap();
    let fd = linux.vfs.open_at(-100, b"/map", 2, 0).unwrap() as u64;
    let shared = call(&mut linux, &mut m, 9, [0, PAGE_SIZE, 3, 1, fd, PAGE_SIZE]);
    let alias = call(&mut linux, &mut m, 9, [0, PAGE_SIZE, 3, 1, fd, PAGE_SIZE]);
    let private = call(&mut linux, &mut m, 9, [0, PAGE_SIZE, 3, 2, fd, PAGE_SIZE]);
    assert_eq!(m.read_array::<4>(private).unwrap(), [7; 4]);
    m.write(private, b"COW!").unwrap();
    m.write(shared, b"SHRD").unwrap();
    assert_eq!(m.read_array::<4>(alias).unwrap(), *b"SHRD");
    assert_eq!(m.read_array::<4>(private).unwrap(), *b"COW!");
    assert_eq!(
        call(&mut linux, &mut m, 9, [0, PAGE_SIZE, 3, 2, fd, 1]),
        error(22)
    );
}
#[test]
fn remap_moves_the_original_mapping_and_rejects_invalid_destinations_before_effects() {
    let mut linux = Linux::new(0);
    let mut m = memory();
    let p = map(&mut linux, &mut m, 0, PAGE_SIZE, 3, 0x22);
    m.write(p, b"MOVE").unwrap();
    assert_eq!(
        call(
            &mut linux,
            &mut m,
            25,
            [p, PAGE_SIZE, 2 * PAGE_SIZE, 0, 0, 0]
        ),
        p
    );
    let target = 0x600000;
    assert_eq!(
        call(
            &mut linux,
            &mut m,
            25,
            [
                p,
                2 * PAGE_SIZE,
                2 * PAGE_SIZE,
                3,
                X86_64Abi::ADDRESS_LIMIT,
                0
            ]
        ),
        error(22)
    );
    assert_eq!(m.read_array::<4>(p).unwrap(), *b"MOVE");
    assert_eq!(
        call(
            &mut linux,
            &mut m,
            25,
            [p, 2 * PAGE_SIZE, 3 * PAGE_SIZE, 3, target, 0]
        ),
        target
    );
    assert_eq!(m.read_array::<4>(target).unwrap(), *b"MOVE");
    assert!(m.is_free(p, 2 * PAGE_SIZE));
    assert_eq!(
        call(
            &mut linux,
            &mut m,
            25,
            [target, 3 * PAGE_SIZE, PAGE_SIZE, 0, 0, 0]
        ),
        target
    );
    assert!(m.is_free(target + PAGE_SIZE, 2 * PAGE_SIZE));
}

#[test]
fn admitted_mapping_retains_its_original_file_after_the_fd_is_replaced() {
    let mut linux = Linux::new(0);
    let mut m = memory();
    linux
        .vfs
        .import_file(b"/first", vec![17; PAGE_SIZE as usize])
        .unwrap();
    linux
        .vfs
        .import_file(b"/second", vec![31; PAGE_SIZE as usize])
        .unwrap();
    let fd = linux.vfs.open_at(-100, b"/first", 2, 0).unwrap();
    let args = [0, PAGE_SIZE, 3, 2, fd as u64, 0];
    assert!(linux.admit_mmap_for::<X86_64Abi>(args, &m).is_ok());
    assert!(linux.has_pending_mmap());
    linux.vfs.close(fd).unwrap();
    assert_eq!(linux.vfs.open_at(-100, b"/second", 2, 0).unwrap(), fd);
    let p = call(&mut linux, &mut m, 9, args);
    assert_eq!(m.read_array::<4>(p).unwrap(), [17; 4]);
    assert!(!linux.has_pending_mmap());
}

#[test]
fn amd64_mapping_queries_and_writeback_retain_owner_and_view_capabilities() {
    let mut linux = Linux::new(0);
    let mut m = memory();
    let base = map(&mut linux, &mut m, 0, 2 * PAGE_SIZE, 3, 0x22);
    m.write(base, b"KEEP").unwrap();
    let resident = m.resident_bytes();
    for (raw, shared, third) in [(26, 227, 4), (27, 232, 0x1000), (28, 233, 14)] {
        let args = [base, 2 * PAGE_SIZE, third, 0, 0, 0];
        assert_eq!(
            X86_64Abi::session_call(SyscallEntry::new(raw, args, 0, 2)),
            SessionCall {
                number: shared,
                args
            }
        );
        assert_eq!(call(&mut linux, &mut m, raw, args), 0);
    }
    assert_eq!(m.read_array::<2>(0x1000).unwrap(), [1, 0]);
    assert_eq!(m.resident_bytes(), resident + PAGE_SIZE as usize); // mincore result page only
    assert_eq!(
        call(
            &mut linux,
            &mut m,
            26,
            [base, PAGE_SIZE, (1 << 32) | 4, 0, 0, 0]
        ),
        0
    );
    assert_eq!(
        call(&mut linux, &mut m, 26, [base + 1, PAGE_SIZE, 4, 0, 0, 0]),
        error(22)
    );
    assert_eq!(
        call(&mut linux, &mut m, 26, [base, PAGE_SIZE, 5, 0, 0, 0]),
        error(22)
    );
    assert_eq!(
        call(&mut linux, &mut m, 28, [base, PAGE_SIZE, 16, 0, 0, 0]),
        0
    );
    assert!(!m.mapping_dumpable(base));
    assert_eq!(
        call(&mut linux, &mut m, 28, [base, PAGE_SIZE, 17, 0, 0, 0]),
        0
    );
    assert!(m.mapping_dumpable(base));
    for address in [base | 0xab00_0000_0000_0000, 1 << 47] {
        for (raw, third) in [(26, 4), (27, 0x1000), (28, 0), (28, 4), (28, 16)] {
            assert_eq!(
                call(
                    &mut linux,
                    &mut m,
                    raw,
                    [address, PAGE_SIZE, third, 0, 0, 0]
                ),
                error(12),
                "raw={raw} third={third} address={address:#x}"
            );
        }
    }
    assert_eq!(m.read_array::<4>(base).unwrap(), *b"KEEP");
    assert!(m.mapping_dumpable(base));
    assert_eq!(
        call(&mut linux, &mut m, 28, [base, PAGE_SIZE, 4, 0, 0, 0]),
        0
    );
    assert_eq!(m.read_array::<4>(base).unwrap(), [0; 4]);
}

#[test]
fn retained_map32_admission_keeps_native_flags_before_mapping() {
    let mut linux = Linux::new(0);
    let mut m = memory();
    let args = [0, PAGE_SIZE, 0, 0x62, u64::MAX, 0];
    assert!(linux.admit_mmap_for::<X86_64Abi>(args, &m).is_ok());
    let at = call(&mut linux, &mut m, 9, args);
    assert!(((1u64 << 30)..(1u64 << 31)).contains(&at), "{at:#x}");
}
