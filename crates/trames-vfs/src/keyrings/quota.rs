// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use crate::{RuntimeInfo, AT_FDCWD};
use keyrings::{Input, Setting};

struct Data;
impl Input for Data {
    fn string(&self, at: u64, _: usize) -> Result<Vec<u8>, Errno> {
        Ok(match at {
            1 => b"user".to_vec(),
            2 => b"keyring".to_vec(),
            _ => format!("{at:05}").into_bytes(),
        })
    }
    fn bytes(&self, _: u64, len: usize) -> Result<Vec<u8>, Errno> {
        Ok(vec![42; len])
    }
}
struct Fixture {
    reg: KeyRegistry,
    task: SessionKeys,
    c: Credentials,
    root: u64,
}
impl Fixture {
    fn new() -> Self {
        let c = Credentials::user(500, 500);
        let reg = KeyRegistry::default();
        let task = SessionKeys::default();
        let root = task.join(&reg, &c, None).unwrap();
        Self { reg, task, c, root }
    }
    fn add(&self, name: u64, len: u64, dest: u64) -> Result<u64, Errno> {
        let kind = if len == 0 { 2 } else { 1 };
        self.task
            .syscall(
                &self.reg,
                &self.c,
                217,
                [kind, name, 1, len, dest, 0],
                &Data,
            )
            .map(|r| r.value)
    }
    fn op(&self, args: [u64; 5]) -> Result<u64, Errno> {
        let [a, b, c, d, e] = args;
        self.task
            .syscall(&self.reg, &self.c, 219, [a, b, c, d, e, 0], &Data)
            .map(|r| r.value)
    }
    fn limit(&self, n: u32) {
        self.reg
            .write(Setting::Bytes(false), n.to_string().as_bytes(), 0)
            .unwrap();
    }
}

#[test]
fn key_limits_are_per_instance_and_apply_at_write_time() {
    let mut root = Vfs::default();
    root.set_runtime_info(1, RuntimeInfo::default());
    let fd = root
        .open_at(AT_FDCWD, b"/proc/sys/kernel/keys/maxbytes", 2, 0)
        .unwrap();
    assert_eq!(root.pread(fd, 40, 0).unwrap(), b"20000\n");
    assert_eq!(root.pwrite(fd, b"0", 0), Err(Errno(22)));
    assert_eq!(root.pwrite(fd, b"2147483648", 0), Err(Errno(22)));
    assert_eq!(root.pwrite(fd, b"8", 0), Ok(1));
    assert_eq!(root.pwrite(fd, b"7", 1), Ok(1));
    let mut v = root.clone();
    v.credentials = Credentials::user(1000, 1000);
    assert_eq!(v.pwrite(fd, b"99", 0), Err(Errno(13)));
    assert_eq!(v.pread(fd, 40, 0).unwrap(), b"8\n");
    let task = SessionKeys::default();
    let named = || Some(b"12345678".to_vec());
    assert_eq!(
        task.join(&v.key_registry(), &v.credentials, named()),
        Err(Errno(122))
    );
    task.join(&Vfs::default().key_registry(), &v.credentials, named())
        .unwrap();
}

#[test]
fn key_lease_retains_object_but_unlink_refunds_parent_and_revoke_refunds_payload() {
    let f = Fixture::new();
    f.limit(5 + 6 + 9 + 4);
    let k = f.add(10, 9, f.root).unwrap();
    let read = f
        .task
        .syscall(&f.reg, &f.c, 219, [11, k, 1, 9, 0, 0], &Data)
        .unwrap();
    assert_eq!(read.output.as_ref().unwrap().1, [42; 9]);
    assert_eq!(f.op([9, k, f.root, 0, 0]), Ok(0));
    assert_eq!(f.add(11, 1, f.root), Err(Errno(122)));
    drop(read);
    let k = f.add(11, 9, f.root).unwrap();
    assert_eq!(f.op([3, k, 0, 0, 0]), Ok(0));
    assert_eq!(f.add(12, 1, f.root), Err(Errno(122)));
    f.limit(5 + 6 + 4 + 6 + 4 + 1);
    let k = f.add(12, 1, f.root).unwrap();
    assert_eq!(f.op([21, k, 0, 0, 0]), Ok(0));
    f.add(13, 1, f.root).unwrap();
}

#[test]
fn key_move_reserves_before_unlink_and_refunds_cycle_error() {
    let f = Fixture::new();
    let a = f.add(10, 0, f.root).unwrap();
    let b = f.add(11, 0, a).unwrap();
    f.limit(25);
    assert_eq!(f.op([30, b, a, f.root, 0]), Err(Errno(122)));
    assert_eq!(f.op([11, a, 0, 0, 0]), Ok(4));
    f.limit(29);
    assert_eq!(f.op([30, a, f.root, b, 0]), Err(Errno(35)));
    assert_eq!(f.op([30, b, a, f.root, 0]), Ok(0));
    assert_eq!(f.op([11, a, 0, 0, 0]), Ok(0));
    assert_eq!(f.op([11, f.root, 0, 0, 0]), Ok(8));
    assert_eq!(f.op([8, b, a, 0, 0]), Ok(0));
    assert_eq!(f.op([30, b, a, f.root, 1]), Err(Errno(17)));
    assert_eq!(f.op([30, b, a, f.root, 0]), Ok(0));
    assert_eq!(f.op([11, f.root, 0, 0, 0]), Ok(8));
}

#[test]
fn concurrent_key_updates_share_exact_capacity_and_lowered_limits_allow_reclaim() {
    let f = Fixture::new();
    let ids: Vec<_> = (10..42).map(|i| f.add(i, 1, f.root).unwrap()).collect();
    f.limit(5 + 32 * 11 + 4 * 100);
    std::thread::scope(|scope| {
        let ready = alloc::sync::Arc::new(std::sync::Barrier::new(32));
        let f = &f;
        let edits = ids
            .iter()
            .map(|&k| {
                let ready = ready.clone();
                scope.spawn(move || {
                    ready.wait();
                    f.op([2, k, 1, 101, 0])
                })
            })
            .collect::<Vec<_>>();
        let mut ok = 0;
        for edit in edits {
            match edit.join().unwrap() {
                Ok(0) => ok += 1,
                Err(Errno(122)) => {}
                result => panic!("{result:?}"),
            }
        }
        assert_eq!(ok, 4);
    });
    f.limit(1);
    for id in ids {
        assert_eq!(f.op([2, id, 1, 1, 0]), Ok(0));
        assert_eq!(f.op([2, id, 1, 2, 0]), Err(Errno(122)));
    }
    assert_eq!(f.op([7, f.root, 0, 0, 0]), Ok(0));
    f.limit(16);
    f.add(42, 1, f.root).unwrap();
}

#[test]
fn key_registry_holds_large_live_set_and_reuses_all_quota_after_clear() {
    let f = Fixture::new();
    f.reg.set_limit(false, 65537);
    f.limit(5 + 65536 * 11);
    for i in 10..65546 {
        f.add(i, 1, f.root).unwrap();
    }
    assert_eq!(f.op([11, f.root, 0, 0, 0]), Ok(65536 * 4));
    assert_eq!(f.add(70000, 1, f.root), Err(Errno(122)));
    assert_eq!(f.op([7, f.root, 0, 0, 0]), Ok(0));
    f.reg.collect();
    f.limit(16);
    f.reg.set_limit(false, 2);
    f.add(10, 1, f.root).unwrap();
}
