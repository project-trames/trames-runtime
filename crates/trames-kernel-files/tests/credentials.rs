// SPDX-License-Identifier: GPL-3.0-or-later
use core::cell::Cell;
use trames_kernel_files::credentials::{
    capabilities::{ALL, NET_RAW, SETUID},
    credential_call, Dumpable, Executable, FileCaps, Identity, Namespace, UserMemory,
};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Ns(u32);

impl Namespace for Ns {
    fn is_initial(&self) -> bool {
        self.0 == 0
    }
    fn global(&self, _: bool, id: u32) -> Option<u32> {
        id.checked_add(self.0).filter(|&n| n != u32::MAX)
    }
    fn local(&self, _: bool, id: u32) -> Option<u32> {
        id.checked_sub(self.0).filter(|_| id != u32::MAX)
    }
    fn visible(&self, group: bool, id: u32) -> u32 {
        self.local(group, id).unwrap_or(0)
    }
    fn may_setgroups(&self) -> bool {
        self.is_initial()
    }
    fn root_applies(&self, root: u32) -> bool {
        root == 0 || root == self.0
    }
}

struct Flag(Cell<bool>);
impl Dumpable for Flag {
    fn get(&self) -> bool {
        self.0.get()
    }
    fn set(&self, value: bool) {
        self.0.set(value)
    }
}

// ID-only calls must never touch the caller's address space.
struct NoMemory;
impl UserMemory for NoMemory {
    fn read_u32(&self, _: u64) -> Result<u32, u32> {
        panic!()
    }
    fn write_u32(&mut self, _: u64, _: u32) -> Result<(), u32> {
        panic!()
    }
    fn check(&self, _: u64, _: usize, _: bool) -> Result<(), u32> {
        panic!()
    }
}

#[test]
fn replay_linux_id_transitions_through_the_credential_abi() {
    // linux-credentials.py produces identical UID and GID records after
    // removing the group column. Replay each input against both ABIs.
    let cases = include_str!("linux-ids.txt");
    assert_eq!(cases.lines().count(), 160);
    for (group, calls) in [(false, [146, 145, 147, 151]), (true, [144, 143, 149, 152])] {
        for row in cases.lines() {
            let words: Vec<i32> = row.split_whitespace().map(|n| n.parse().unwrap()).collect();
            let (args, expected) = words.split_at(words.len() - 5);
            let mut a = [0; 6];
            for (slot, value) in a.iter_mut().zip(&args[1..]) {
                *slot = *value as u64;
            }
            let mut c = Identity::user(Ns(0), 1101, 1101);
            [c.euid, c.suid, c.fsuid] = [1102, 1103, 1103];
            [c.egid, c.sgid, c.fsgid] = [1102, 1103, 1103];
            let flag = Flag(Cell::new(true));
            let result = credential_call(
                &mut c,
                &flag,
                1,
                calls[args[0] as usize],
                a,
                &mut NoMemory,
                |_| panic!(),
            )
            .map_or_else(|e| -(e as i32), |r| r.value as i32);
            let ids = if group {
                [c.gid, c.egid, c.sgid, c.fsgid]
            } else {
                [c.uid, c.euid, c.suid, c.fsuid]
            };
            assert_eq!(result, expected[0], "group={group} {row}");
            assert_eq!(
                ids.map(|id| id as i32),
                &expected[1..],
                "group={group} {row}"
            );
            assert_eq!(flag.get(), ids[1] == 1102 && ids[3] == 1103);
        }
    }
}

#[test]
fn filesystem_id_reset_and_effective_mask_follow_linux() {
    let omit = u32::MAX;
    for group in [false, true] {
        for (kind, args, expected_fs) in [
            (0, [0; 3], 0),
            (1, [omit; 3], 0),
            (2, [omit; 3], 65534),
            (2, [0, omit, omit], 65534),
            (2, [omit, 0, omit], 0),
            (2, [omit, omit, 0], 65534),
            (3, [0; 3], 0),
        ] {
            let mut c = Identity::<Ns>::default();
            assert_eq!(c.set_fs_id(group, 65534), 0);
            let dropped = if group { 0 } else { 0x1_0800_021f };
            assert_eq!(c.caps.effective ^ ALL, dropped);
            match kind {
                0 => c.set_id(group, 0).unwrap(),
                1 => c.set_re_ids(group, omit, omit).unwrap(),
                2 => c.set_res_ids(group, args).unwrap(),
                _ => assert_eq!(c.set_fs_id(group, 0), 65534),
            }
            assert_eq!(if group { c.fsgid } else { c.fsuid }, expected_fs);
            assert_eq!(c.caps.effective ^ ALL, if kind == 3 { 0 } else { dropped });
        }
    }
}

#[test]
fn overflow_zero_does_not_authorize_unmapped_root() {
    let mut c = Identity::user(Ns(1000), 0, 0);
    assert_eq!(c.local_id(false, 0), 0);
    assert_eq!(c.caps.permitted, 0);
    c.enter_namespace(Ns(2000));
    assert!(c.has_local_cap(SETUID));
    assert!(!c.has_cap(SETUID));
    c.use_real_ids();
    assert_eq!(c.caps.effective, 0);
    let root = Identity::user(Ns(1000), 1000, 1000);
    assert!(root.has_local_cap(SETUID));
    assert!(!root.has_cap(SETUID));
    let mut user = Identity::user(Ns(1000), 1001, 1001);
    let exe = Executable::accept(&user, 0, 0, 0o6755, false, None).unwrap();
    exe.apply(&mut user, true, false, false);
    assert_eq!(user.fs_identity(), [1001; 4]);
}

#[test]
fn late_no_new_privs_is_shared_across_namespace_entry_but_not_fork() {
    let mut task = Identity::user(Ns(0), 1001, 1001);
    let observer = task.clone();
    let child = task.caps.no_new_privs.fork();
    task.enter_namespace(Ns(1000));
    task.caps.set(0, 0, 0).unwrap();
    let exe = Executable::accept(&task, 1000, 1000, 0o6755, false, None).unwrap();
    let mut elevated = task.clone();
    assert!(!exe.apply(&mut elevated, true, false, false).dumpable);
    assert_eq!(elevated.fs_identity(), [1000; 4]);
    assert!(elevated.secure_exec());
    for (shared, traced) in [(true, false), (false, true)] {
        let mut retry = task.clone();
        let outcome = exe.apply(&mut retry, true, shared, traced);
        assert_eq!(outcome.restricted, traced);
        assert_eq!(retry.fs_identity(), [1001; 4]);
        assert_eq!(retry.caps.permitted, 0);
    }
    observer.caps.no_new_privs.set();
    assert!(exe.apply(&mut task, true, false, false).restricted);
    assert_eq!(task.fs_identity(), [1001; 4]);
    assert!(!child.get());
}

#[test]
fn file_caps_roundtrip_namespace_root_bounding_and_nosuid() {
    let bit = 1 << NET_RAW;
    let file = FileCaps {
        root: 1000,
        permitted: bit,
        inheritable: 1 << 37,
        effective: true,
    };
    for (ns, size) in [(Ns(0), 24), (Ns(1000), 20)] {
        let mut bytes = file.encode(&ns).unwrap();
        assert_eq!(bytes.len(), size);
        assert_eq!(FileCaps::decode(&bytes, &ns), Ok(file));
        bytes[0] |= 2;
        assert_eq!(FileCaps::decode(&bytes, &ns), Err(22));
    }
    let mut c = Identity::user(Ns(1000), 1001, 1001);
    c.caps.bounding &= !bit;
    assert_eq!(
        Executable::accept(&c, 1000, 1000, 0o755, false, Some(file)).err(),
        Some(1)
    );
    let nosuid = Executable::accept(&c, 1000, 1000, 0o6755, true, Some(file)).unwrap();
    assert!(nosuid.apply(&mut c, true, false, false).dumpable);
    assert_eq!(c.caps.permitted, 0);
    c.caps.bounding |= bit;
    let exe = Executable::accept(&c, 1000, 1000, 0o755, false, Some(file)).unwrap();
    assert!(!exe.apply(&mut c, true, false, false).dumpable);
    assert!(c.secure_exec());
    assert_eq!(c.caps.effective, bit);
}

#[test]
fn ambient_is_bounded_by_both_masks_and_locked_securebits_survive_exec() {
    let bit = 1 << NET_RAW;
    let mut c = Identity::<Ns>::default();
    c.caps.prctl([28, 4 | 8, 0, 0, 0, 0]).unwrap();
    assert_eq!(c.caps.prctl([28, 8, 0, 0, 0, 0]), Err(1));
    c.set_id(false, 1000).unwrap();
    let raise = [47, 2, NET_RAW as u64, 0, 0, 0];
    assert_eq!(c.caps.prctl(raise), Err(1));
    c.caps.set(bit, bit, bit).unwrap();
    c.caps.prctl(raise).unwrap();
    let exe = Executable::accept(&c, 0, 0, 0o755, false, None).unwrap();
    assert!(exe.apply(&mut c, true, false, false).dumpable);
    assert_eq!(c.caps.securebits, 12);
    assert_eq!(c.caps.ambient, bit);
    assert_eq!(c.caps.effective, bit);
    c.caps.set(bit, bit, 0).unwrap();
    assert_eq!(c.caps.ambient, 0);
    assert_eq!(c.caps.prctl(raise), Err(1));
}

#[test]
fn failed_capset_and_group_copyin_never_publish_a_partial_identity() {
    struct Input([u32; 8]);
    impl UserMemory for Input {
        fn read_u32(&self, address: u64) -> Result<u32, u32> {
            self.0.get((address / 4) as usize).copied().ok_or(14)
        }
        fn write_u32(&mut self, _: u64, _: u32) -> Result<(), u32> {
            panic!()
        }
        fn check(&self, address: u64, length: usize, write: bool) -> Result<(), u32> {
            assert_eq!((address, length, write), (8, 24, false));
            Ok(())
        }
    }
    let mut memory = Input([0x2008_0522, 0, 1, 0, 0, 0, 0, 17]);
    let mut c = Identity::<Ns>::default();
    c.groups.push(12);
    let old = c.clone();
    let flag = Flag(Cell::new(true));
    for (number, args, errno) in [(91, [0, 8, 0, 0, 0, 0], 1), (159, [2, 28, 0, 0, 0, 0], 14)] {
        let result = credential_call(&mut c, &flag, 1, number, args, &mut memory, |_| panic!());
        assert_eq!(result.err(), Some(errno));
        assert_eq!(c, old);
        assert!(flag.get());
    }
    c.enter_namespace(Ns(1000));
    let denied = credential_call(
        &mut c,
        &flag,
        1,
        159,
        [1, 28, 0, 0, 0, 0],
        &mut NoMemory,
        |_| panic!(),
    );
    assert_eq!(denied.err(), Some(1));
    assert_eq!(c.groups, [12]);
}
