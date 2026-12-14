// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use trames_execution::{Aarch64State, GuestAbi, X86_64UserState};
use trames_memory::{Memory, Permissions, PAGE_SIZE};

fn memory() -> Memory {
    let mut memory = Memory::default();
    memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
    memory
}
fn import<A: CloneAbi + UserAbi>(
    memory: &mut Memory,
    number: u64,
    args: [u64; 6],
) -> Result<CloneFor<A>, Errno> {
    CloneFor::import(SyscallEntry::new(number, args, 0x4000, 0x4002), memory).unwrap()
}
fn clone3<A: CloneAbi + UserAbi>(
    memory: &mut Memory,
    words: [u64; 11],
    size: u64,
) -> Result<CloneFor<A>, Errno> {
    memory.write(0x1000, &[0; 96]).unwrap();
    for (i, value) in words.into_iter().enumerate() {
        memory
            .write_array(0x1000 + i as u64 * 8, value.to_le_bytes())
            .unwrap();
    }
    import(memory, 435, [0x1000, size, 0, 0, 0, 0])
}

#[test]
fn legacy_entry_uses_each_guest_argument_order_and_low_32_flag_bits() {
    let mut memory = memory();
    let raw = [0x1234_0000_0011, 0x7001, 0x1100, 0x1200, 0x1300, 99];
    let x = import::<X86_64Abi>(&mut memory, 0x1234_0000_0038, raw).unwrap();
    let arm = import::<Aarch64Abi>(&mut memory, 220, raw).unwrap();
    assert_eq!((x.arguments.child_tid, x.arguments.tls), (0x1200, 0x1300));
    assert_eq!(
        (arm.arguments.child_tid, arm.arguments.tls),
        (0x1300, 0x1200)
    );
    assert_eq!(x.arguments.flags, 17);
    assert_eq!(arm.arguments.flags, 17);
    assert_eq!(
        x.arguments,
        CloneArguments {
            flags: 17,
            stack: 0x7001,
            parent_tid: 0x1100,
            tls: 0x1300,
            child_tid: 0x1200
        }
    );
    assert!(
        CloneFor::<X86_64Abi>::import(SyscallEntry::new(220, raw, 0, 4), &mut memory).is_none()
    );
    assert!(
        CloneFor::<Aarch64Abi>::import(SyscallEntry::new(56, raw, 0, 2), &mut memory).is_none()
    );
    assert!(
        CloneFor::<X86_64Abi>::import(SyscallEntry::new(0x4000_0038, raw, 0, 2), &mut memory)
            .is_none()
    );
}

#[test]
fn fork_vfork_decode_only_for_amd64_and_ignore_unused_registers() {
    let mut memory = memory();
    for (number, flags) in [(57, 17), (58, 0x4111)] {
        let call = import::<X86_64Abi>(&mut memory, number, [u64::MAX; 6]).unwrap();
        assert_eq!(
            call.arguments,
            CloneArguments {
                flags,
                stack: 0,
                parent_tid: 0,
                tls: 0,
                child_tid: 0
            }
        );
        assert_eq!((call.pidfd_address, call.cgroup), (0, None));
        assert!(CloneFor::<Aarch64Abi>::import(
            SyscallEntry::new(number, [0; 6], 0, 4),
            &mut memory
        )
        .is_none());
    }
    for flags in [CLONE_PIDFD | 0x100000, CLONE_PIDFD | 0x400000] {
        assert_eq!(
            import::<X86_64Abi>(&mut memory, 56, [flags, 0, 0x1100, 0, 0, 0]),
            Err(Errno(22))
        );
    }
}

#[test]
fn clone3_versions_share_named_fields_and_snapshot_imported_input() {
    for size in [64, 65, 72, 80, 88, 96] {
        let mut memory = memory();
        let words = [
            CLONE_SETTLS | 0x100000 | (1 << 32),
            0x1100,
            0x1200,
            0x1300,
            17,
            0x7001,
            0xfff,
            0x12345,
            0,
            0,
            0,
        ];
        let x = clone3::<X86_64Abi>(&mut memory, words, size).unwrap();
        let arm = clone3::<Aarch64Abi>(&mut memory, words, size).unwrap();
        assert_eq!(x.arguments, arm.arguments);
        assert_eq!(
            x.arguments,
            CloneArguments {
                flags: words[0] | 17,
                stack: 0x8000,
                parent_tid: 0x1300,
                tls: 0x12345,
                child_tid: 0x1200
            }
        );
        assert_eq!((x.pidfd_address, x.cgroup), (0x1100, None));
        memory.write(0x1000, &[0xff; 96]).unwrap();
        let mut child = X86_64UserState::default();
        x.child_start().unwrap().apply(&mut child);
        assert_eq!((child.regs.rsp, child.fs_base), (0x8000, 0x12345));
    }
}

#[test]
fn clone3_import_uses_guest_pointer_rules_before_reading_aliases() {
    let mut memory = memory();
    memory.write_array(0x1020, 17u64.to_le_bytes()).unwrap();
    let tagged = 0xff00_0000_0000_1000;
    assert_eq!(
        import::<X86_64Abi>(&mut memory, 435, [tagged, 88, 0, 0, 0, 0]),
        Err(Errno(14))
    );
    assert_eq!(
        import::<Aarch64Abi>(&mut memory, 435, [tagged, 88, 0, 0, 0, 0])
            .unwrap()
            .arguments
            .flags,
        17
    );
    for address in [0, X86_64Abi::ADDRESS_LIMIT - 63, 1 << 47, u64::MAX - 31] {
        assert_eq!(
            import::<X86_64Abi>(&mut memory, 435, [address, 64, 0, 0, 0, 0]),
            Err(Errno(14))
        );
    }
    for (size, error) in [(0, 22), (63, 22), (4097, 7), (u64::MAX, 7)] {
        assert_eq!(
            import::<X86_64Abi>(&mut memory, 435, [tagged, size, 0, 0, 0, 0]),
            Err(Errno(error))
        );
    }
}

#[test]
fn clone3_validates_extension_signal_tid_cgroup_and_pidfd_fields() {
    let mut memory = memory();
    for (index, value) in [
        (0, 1),
        (0, 0x400000),
        (0, (1 << 32) | 0x800),
        (4, 65),
        (8, 1),
        (9, 1),
    ] {
        let mut words = [0; 11];
        words[index] = value;
        assert_eq!(clone3::<X86_64Abi>(&mut memory, words, 88), Err(Errno(22)));
    }
    for flags in [0x8000, 0x10000] {
        let mut words = [0; 11];
        words[0] = flags;
        words[4] = 17;
        assert_eq!(clone3::<X86_64Abi>(&mut memory, words, 88), Err(Errno(22)));
    }
    let mut words = [0; 11];
    words[0] = CLONE_INTO_CGROUP;
    words[10] = 12;
    assert_eq!(clone3::<X86_64Abi>(&mut memory, words, 80), Err(Errno(22)));
    let call = clone3::<X86_64Abi>(&mut memory, words, 88).unwrap();
    assert_eq!((call.arguments.flags, call.cgroup), (0, Some(12)));
    words[10] = i32::MAX as u64 + 1;
    assert_eq!(clone3::<X86_64Abi>(&mut memory, words, 88), Err(Errno(22)));
    words = [0; 11];
    words[0] = CLONE_PIDFD | 0x100000;
    words[1] = 0x1100;
    words[3] = 0x1100;
    assert_eq!(clone3::<X86_64Abi>(&mut memory, words, 88), Err(Errno(22)));
    words[3] = 0x1200;
    let call = clone3::<X86_64Abi>(&mut memory, words, 88).unwrap();
    assert_eq!(
        (call.pidfd_address, call.arguments.parent_tid),
        (0x1100, 0x1200)
    );
    memory.write(0x1058, &[1]).unwrap();
    assert_eq!(
        import::<X86_64Abi>(&mut memory, 435, [0x1000, 96, 0, 0, 0, 0]),
        Err(Errno(7))
    );
}

#[test]
fn clone3_stack_range_is_static_and_does_not_require_mapped_or_aligned_stack() {
    let mut memory = memory();
    for (stack, size) in [
        (0, 1),
        (1, 0),
        (u64::MAX, 1),
        (1 << 47, 16),
        (X86_64Abi::ADDRESS_LIMIT - 7, 8),
    ] {
        let mut words = [0; 11];
        words[5] = stack;
        words[6] = size;
        assert_eq!(clone3::<X86_64Abi>(&mut memory, words, 88), Err(Errno(22)));
    }
    for (stack, size, top) in [
        (0, 0, 0),
        (0x7001, 2, 0x7003),
        (X86_64Abi::ADDRESS_LIMIT - 7, 7, X86_64Abi::ADDRESS_LIMIT),
    ] {
        let mut words = [0; 11];
        words[5] = stack;
        words[6] = size;
        assert_eq!(
            clone3::<X86_64Abi>(&mut memory, words, 88)
                .unwrap()
                .arguments
                .stack,
            top
        );
    }
    let mut words = [0; 11];
    words[5] = 1 << 47;
    words[6] = 0x1000;
    assert!(clone3::<Aarch64Abi>(&mut memory, words, 88).is_ok());
}

#[test]
fn amd64_child_edits_only_return_stack_and_requested_fs_context() {
    let mut parent = X86_64UserState::default();
    parent.regs.rax = 56;
    parent.regs.rip = 0x400003;
    parent.regs.rsp = 0x7000;
    parent.regs.rcx = 0x400003;
    parent.regs.r11 = 0x246;
    parent.regs.rflags = 0x246;
    parent.regs.rbx = 0xfeed;
    parent.fs_base = 0x1111;
    parent.gs_base = 0x2222;
    parent.fs_selector = 7;
    parent.gs_selector = 8;
    parent.fp.0[160..176].fill(0xab);
    parent.trap = 14;
    parent.fault_address = 0x1234;
    for (stack, tls) in [
        (0, None),
        (0x8001, None),
        (0, Some(0)),
        (u64::MAX, Some(X86_64Abi::ADDRESS_LIMIT - 1)),
    ] {
        let mut child = parent.clone();
        ChildStartFor::<X86_64Abi>::new(stack, tls)
            .unwrap()
            .apply(&mut child);
        let mut expected = parent.clone();
        expected.regs.rax = 0;
        if stack != 0 {
            expected.regs.rsp = stack;
        }
        if let Some(tls) = tls {
            expected.fs_base = tls;
            expected.fs_selector = 0;
        }
        assert_eq!(child, expected);
        assert_eq!(parent.regs.rax, 56);
    }
    for tls in [
        X86_64Abi::ADDRESS_LIMIT,
        1 << 47,
        0xff00_0000_0000_1000,
        u64::MAX,
    ] {
        assert_eq!(ChildStartFor::<X86_64Abi>::new(0x8000, Some(tls)), Err(1));
    }
}

#[test]
fn arm_child_keeps_existing_stack_tls_and_full_inherited_context_rules() {
    let parent = Aarch64State {
        registers: [42; 31],
        sp: 0x7000,
        pc: 0x4004,
        tpidr_el0: 0x1111,
        tpidr2_el0: 0x2222,
        vectors: [123; 32],
        ..Default::default()
    };
    for (stack, tls) in [(0, None), (0x8000, Some(u64::MAX)), (0, Some(0))] {
        let mut child = parent.clone();
        ChildStartFor::<Aarch64Abi>::new(stack, tls)
            .unwrap()
            .apply(&mut child);
        let mut expected = parent.clone();
        expected.registers[0] = 0;
        if stack != 0 {
            expected.sp = stack;
        }
        if let Some(tls) = tls {
            expected.tpidr_el0 = tls;
        }
        assert_eq!(child, expected);
    }
}

#[test]
fn thread_pidfd_requires_deployment_support_and_its_own_output() {
    let mut memory = memory();
    let mut words = [0; 11];
    words[0] = THREAD | VM | SIGHAND | CLONE_PIDFD | PARENT_SETTID;
    words[1] = 0x1100;
    words[3] = 0x1200;
    let request = clone3::<Aarch64Abi>(&mut memory, words, 88).unwrap();
    assert!(matches!(request.admit(|| true, || true, || false), Err(22)));
    let request = clone3::<Aarch64Abi>(&mut memory, words, 88).unwrap();
    let plan = request
        .admit_with_thread_pidfd(true, || true, || true, || false)
        .unwrap();
    assert!(plan.threaded);
    assert_eq!((plan.pidfd, plan.parent_tid), (Some(0x1100), Some(0x1200)));
}
