// SPDX-License-Identifier: GPL-3.0-or-later
//! Same inputs as tests/abi/linux-clone3.c, without Memory, VFS or a scheduler.
use trames_execution::{Aarch64Abi, SyscallEntry, X86_64Abi};
use trames_kernel::clone::{CloneAbi, CloneFor, CLONE_INTO_CGROUP, CLONE_PIDFD, CLONE_SETTLS};
use trames_kernel::credentials::namespace::transition::*;

fn native_cases<A: CloneAbi>(admin: bool) {
    const PID_PARENT: u64 = CLONE_PIDFD | 0x100000;
    const CLEAR: u64 = 1 << 32;
    for (name, size, flags, signal, expected) in [
        ("short", 63, 0, 17, 22),
        ("v0", 64, 0, 17, 0),
        ("partial", 65, 0, 17, 0),
        ("v1", 80, 0, 17, 0),
        ("v2", 88, 0, 17, 0),
        ("zero-tail", 96, 0, 17, 0),
        ("nonzero-tail", 96, 0, 17, 7),
        ("large", 4097, 0, 17, 7),
        ("signal-in-flags", 88, 17, 0, 22),
        ("invalid-signal", 88, 0, 65, 22),
        ("detached", 88, 0x400000, 17, 22),
        ("sighand", 88, SIGHAND, 17, 22),
        ("clear-sighand", 88, CLEAR, 17, 0),
        ("conflicting-sighand", 88, CLEAR | SIGHAND, 17, 22),
        ("thread-signal", 88, THREAD, 17, 22),
        ("thread", 88, THREAD, 0, 22),
        ("mount-fs", 88, CLONE_NEWNS | FS, 17, 22),
        (
            "ipc-sem",
            88,
            CLONE_NEWIPC | SYSVSEM,
            17,
            if admin { 22 } else { 1 },
        ),
        ("user-fs", 88, CLONE_NEWUSER | FS, 17, 22),
        ("short-cgroup", 80, CLONE_INTO_CGROUP, 17, 22),
        ("invalid-cgroup", 88, CLONE_INTO_CGROUP, 17, 22),
        ("pidfd", 88, CLONE_PIDFD, 17, 0),
        ("pidfd-parent", 88, PID_PARENT, 17, 0),
        ("pidfd-alias", 88, PID_PARENT, 17, 22),
        ("stack-only", 88, 0, 17, 22),
        ("size-only", 88, 0, 17, 22),
        ("set-tid-only", 88, 0, 17, 22),
    ] {
        let mut words = [flags, 0x2000, 0, 0x2004, signal, 0, 0, 0, 0, 0, 0, 0];
        match name {
            "nonzero-tail" => words[11] = 1,
            "invalid-cgroup" => words[10] = u64::MAX,
            "pidfd-alias" => words[3] = words[1],
            "stack-only" => words[5] = 0x1000,
            "size-only" => words[6] = 4096,
            "set-tid-only" => words[8] = 0x2004,
            _ => {}
        }
        let entry = SyscallEntry::<A>::new(435, [0x1000, size, 0, 0, 0, 0], 0, 0);
        let mut copied = false;
        let result = CloneFor::decode(entry, |addr, buf| {
            assert_eq!((addr, buf.len()), (0x1000, size as usize));
            copied = true;
            buf.copy_from_slice(&words.map(u64::to_le_bytes).as_flattened()[..buf.len()]);
            Ok(())
        })
        .unwrap()
        .and_then(|req| req.admit(|| true, || false, || admin));
        assert_eq!(copied, (64..=4096).contains(&size));
        assert_eq!(
            result.as_ref().err().copied().unwrap_or(0),
            expected,
            "{name} admin={admin}"
        );
        if let Ok(plan) = result {
            assert_eq!(plan.exit_signal, 17);
            assert_eq!(plan.clear_sighand, flags == CLEAR);
            assert_eq!(plan.pidfd, (flags & CLONE_PIDFD != 0).then_some(0x2000));
            assert_eq!(plan.parent_tid, (flags == PID_PARENT).then_some(0x2004));
        }
    }
}

#[test]
fn clone3_linux_matrix() {
    for admin in [false, true] {
        native_cases::<Aarch64Abi>(admin);
        native_cases::<X86_64Abi>(admin);
    }
}

fn unused() -> bool {
    panic!("unrelated caller lookup")
}

#[test]
fn clone_legacy_sharing_tid_and_parentage() {
    let thread = THREAD | VM | SIGHAND | FS | FILES | SYSVSEM | 0x1200000 | 0x800000;
    let decode = |flags| {
        CloneFor::<Aarch64Abi>::decode(
            SyscallEntry::new(220, [flags, 0, 0, 0, 0x1200, 0], 0, 0),
            |_, _| panic!("legacy user copy"),
        )
        .unwrap()
        .unwrap()
    };
    let plan = decode(thread).admit(|| true, unused, unused).unwrap();
    assert!(plan.threaded && plan.inherit_parent && !plan.vfork && !plan.trace);
    assert!(
        plan.share_vm
            && plan.share_fs
            && plan.share_files
            && plan.share_sem_undo
            && plan.share_sighand
    );
    assert_eq!((plan.child_tid, plan.clear_tid), (Some(0x1200), 0x1200));
    assert_eq!(
        decode(thread).admit(|| false, unused, unused).unwrap_err(),
        22
    );
    assert_eq!(
        decode(0x8000).admit(unused, || true, unused).unwrap_err(),
        22
    );
    for flags in [
        thread | CLONE_NEWPID,
        thread | CLONE_NEWUSER,
        thread | 17,
        CLONE_NEWPID | 0x8000,
        0x2000,
    ] {
        assert_eq!(decode(flags).admit(unused, unused, unused).unwrap_err(), 22);
    }
    let threaded = decode(thread | CLONE_PIDFD)
        .admit(|| true, unused, unused)
        .unwrap();
    assert!(threaded.threaded);
    assert_eq!((threaded.pidfd, threaded.parent_tid), (Some(0), None));
    assert_eq!(
        decode(thread | CLONE_PIDFD)
            .admit(|| false, unused, unused)
            .unwrap_err(),
        22
    );
    let plan = decode(CLONE_PIDFD | 17)
        .admit(unused, unused, unused)
        .unwrap();
    assert_eq!(plan.pidfd, Some(0));
    assert_eq!(plan.parent_tid, None);
    let plan = decode(
        CLONE_NEWUSER
            | CLONE_NEWIPC
            | CLONE_NEWNS
            | CLONE_NEWPID
            | CLONE_NEWNET
            | CLONE_NEWUTS
            | CLONE_NEWCGROUP,
    )
    .admit(unused, unused, unused)
    .unwrap();
    assert!(
        plan.new_user
            && plan.new_pid
            && plan.new_uts
            && plan.new_mounts
            && plan.new_net
            && plan.new_ipc
            && plan.new_cgroup
    );
}

#[test]
fn amd64_fork_vfork_and_tls() {
    for number in [57, 58] {
        let request = CloneFor::<X86_64Abi>::decode(
            SyscallEntry::new(number, [u64::MAX; 6], 0, 0),
            |_, _| panic!(),
        )
        .unwrap()
        .unwrap();
        let plan = request.admit(unused, unused, unused).unwrap();
        assert_eq!((plan.share_vm, plan.vfork), (number == 58, number == 58));
        assert_eq!(plan.exit_signal, 17);
    }
    let entry = SyscallEntry::<X86_64Abi>::new(56, [CLONE_SETTLS, 0, 0, 0, u64::MAX, 0], 0, 0);
    let request = CloneFor::decode(entry, |_, _| panic!()).unwrap().unwrap();
    assert_eq!(request.admit(unused, unused, unused).unwrap_err(), 1);
}
