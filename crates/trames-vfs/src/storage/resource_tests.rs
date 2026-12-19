// SPDX-License-Identifier: GPL-3.0-or-later
//! Native metadata admission retains original targets and published phases.
use super::*;

pub(super) struct Store(pub(super) PathBuf);
impl Store {
    pub(super) fn new() -> Self {
        Self(std::env::temp_dir().join(format!(
            "trames-metadata-origin-{}-{}",
            std::process::id(),
            trames_memory::new_backing_identity(),
        )))
    }
}
impl Drop for Store {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
fn write(v: &mut Vfs, path: &[u8], bytes: &[u8]) {
    let fd = v.open_at(AT_FDCWD, path, 2, 0).unwrap();
    assert_eq!(v.write(fd, bytes).unwrap(), bytes.len());
    v.close(fd).unwrap();
}
fn stat(v: &mut Vfs, group: &str, field: &str) -> u64 {
    let path = format!("/sys/fs/cgroup/{group}/io.stat");
    let fd = v.open_at(AT_FDCWD, path.as_bytes(), 0, 0).unwrap();
    let bytes = v.pread(fd, 4096, 0).unwrap();
    v.close(fd).unwrap();
    String::from_utf8(bytes)
        .unwrap()
        .split_whitespace()
        .find_map(|part| part.strip_prefix(field).map(|value| value.parse().unwrap()))
        .unwrap_or(0)
}
fn fixture(store: &Store) -> (Vfs, u32, NodeRef) {
    let mut v = Vfs::open_disk(&store.0, Default::default()).unwrap();
    v.set_runtime_info(1, Default::default());
    v.import_file(b"/file", b"original".to_vec()).unwrap();
    let fd = v.open_at(AT_FDCWD, b"/file", 2, 0).unwrap();
    let node = v
        .descriptor(fd)
        .unwrap()
        .open
        .borrow()
        .node
        .clone()
        .unwrap();
    write(&mut v, b"/sys/fs/cgroup/cgroup.subtree_control", b"+io");
    for path in [b"/sys/fs/cgroup/a".as_slice(), b"/sys/fs/cgroup/b"] {
        v.mkdir_at(AT_FDCWD, path, 0o755).unwrap();
    }
    write(&mut v, b"/sys/fs/cgroup/a/cgroup.procs", b"1");
    (v, fd, node)
}
fn xattr(fd: u32, name: &[u8], value: Vec<u8>, flags: u32) -> NamespaceCall {
    NamespaceCall::Xattr {
        fd: fd as i32,
        path: None,
        follow: true,
        name: name.to_vec(),
        value: Some(value),
        flags,
    }
}
fn waiting(work: FileWork) -> FileWork {
    let FileOutcome::Waiting(work) = work.run() else {
        panic!("metadata resource wait")
    };
    assert!(!work.ready());
    work
}
fn finish(work: FileWork) -> Result<u64> {
    let FileOutcome::Complete(reply) = work.run() else {
        panic!("original metadata completion")
    };
    match reply.result? {
        FileValue::Count(count) => Ok(count),
        _ => panic!("metadata result"),
    }
}
fn caps(bit: u32) -> Vec<u8> {
    let mut record = vec![0; 20];
    record[..4].copy_from_slice(&0x0200_0001u32.to_le_bytes());
    record[4..8].copy_from_slice(&(1u32 << bit).to_le_bytes());
    record
}

#[test]
fn an_xattr_manifest_wait_rolls_back_until_the_original_inode_can_commit() {
    for cancel in [false, true] {
        let store = Store::new();
        let (mut v, fd, node) = fixture(&store);
        let original_time = node.borrow().times;
        let original_manifest = crate::storage::test_image(&store.0);
        write(&mut v, b"/sys/fs/cgroup/a/io.max", b"253:1 wbps=1");
        let task = v.cgroup_task(1).unwrap();
        let scope = task.resource_scope();
        let work =
            waiting(
                v.path_queries()
                    .namespace_work(xattr(fd, b"user.test", b"value".to_vec(), 1)),
            );
        assert!(!node.borrow().xattrs.contains_key(b"user.test".as_slice()));
        assert_eq!(node.borrow().times, original_time);
        assert_eq!(crate::storage::test_image(&store.0), original_manifest);
        assert!(!store.0.join("manifest.new").exists());
        assert_eq!(stat(&mut v, "a", "wios="), 0);
        drop(scope);
        // Both metadata and namespace locks are free during the budget wait.
        v.rename_at(AT_FDCWD, b"/file", AT_FDCWD, b"/original", 0)
            .unwrap();
        v.close(fd).unwrap();
        let reused = v.open_at(AT_FDCWD, b"/file", 0x42, 0o600).unwrap();
        assert_eq!(reused, fd);
        write(&mut v, b"/sys/fs/cgroup/b/cgroup.procs", b"1");
        let _other = task.resource_scope();
        if cancel {
            drop(work);
            assert!(!node.borrow().xattrs.contains_key(b"user.test".as_slice()));
            assert_eq!(stat(&mut v, "a", "wios="), 0);
        } else {
            write(&mut v, b"/sys/fs/cgroup/a/io.max", b"253:1 wbps=max");
            assert!(work.ready());
            assert_eq!(finish(work), Ok(0));
            assert_eq!(
                node.borrow().xattrs.get(b"user.test".as_slice()),
                Some(&b"value".to_vec())
            );
            assert_eq!(
                v.get_xattr(fd as i32, None, true, b"user.test"),
                Err(Errno(61))
            );
            assert_eq!(stat(&mut v, "a", "wios="), 1);
            assert_eq!(
                stat(&mut v, "a", "wbytes="),
                crate::storage::test_record_bytes(&store.0)
            );
        }
        assert_eq!(stat(&mut v, "b", "wios="), 0);
    }
}

#[test]
fn a_manifest_open_failure_refunds_unissued_credit_and_preserves_the_existing_temporary_file() {
    let store = Store::new();
    let (mut v, fd, node) = fixture(&store);
    write(&mut v, b"/sys/fs/cgroup/a/io.max", b"253:1 wiops=1");
    crate::storage::block_publication(&store.0).unwrap();
    let task = v.cgroup_task(1).unwrap();
    let _scope = task.resource_scope();
    assert_eq!(
        finish(
            v.path_queries()
                .namespace_work(xattr(fd, b"user.test", b"first".to_vec(), 1))
        ),
        Err(Errno(5))
    );
    assert!(!node.borrow().xattrs.contains_key(b"user.test".as_slice()));
    assert!(store.0.join("manifest.wal").is_dir());
    assert_eq!(stat(&mut v, "a", "wios="), 0);
    crate::storage::unblock_publication(&store.0).unwrap();
    // No timer advance or quota reset: the first request issued no write.
    assert_eq!(
        finish(
            v.path_queries()
                .namespace_work(xattr(fd, b"user.test", b"second".to_vec(), 1))
        ),
        Ok(0)
    );
    assert_eq!(stat(&mut v, "a", "wios="), 1);
}

#[test]
fn capability_creation_keeps_its_published_sidecar_while_the_manifest_waits() {
    for cancel in [false, true] {
        let store = Store::new();
        let expected = caps(capabilities::SETUID);
        {
            let (mut v, fd, node) = fixture(&store);
            let notify = v.inotify_init(O_NONBLOCK).unwrap();
            v.inotify_add(notify, b"/file", inotify::ATTRIB).unwrap();
            write(&mut v, b"/sys/fs/cgroup/a/io.max", b"253:1 wiops=1");
            let task = v.cgroup_task(1).unwrap();
            let scope = task.resource_scope();
            let work = waiting(v.path_queries().namespace_work(xattr(
                fd,
                file_caps::NAME,
                expected.clone(),
                1,
            )));
            let time = node.borrow().times[2];
            let inode = node.borrow().inode;
            let sidecar = store.0.join("objects").join(format!("{inode:016x}.cap"));
            let original_sidecar = std::fs::read(&sidecar).unwrap();
            assert_eq!(
                v.get_xattr(fd as i32, None, true, file_caps::NAME).unwrap(),
                expected
            );
            assert_eq!(stat(&mut v, "a", "wios="), 1);
            assert_eq!(stat(&mut v, "a", "wbytes="), original_sidecar.len() as u64);
            assert_eq!(v.read(notify, 4096), Err(Errno(11)));
            assert!(!store.0.join("manifest.new").exists());
            assert!(!sidecar.with_extension("new").exists());
            drop(scope);
            write(&mut v, b"/sys/fs/cgroup/b/cgroup.procs", b"1");
            let _other = task.resource_scope();
            if cancel {
                drop(work);
                // Cancellation after a real namespace publication preserves
                // that effect; it does not perform destructor-side disk IO.
                assert_eq!(v.read(notify, 4096), Err(Errno(11)));
            } else {
                write(&mut v, b"/sys/fs/cgroup/a/io.max", b"253:1 wiops=max");
                assert_eq!(finish(work), Ok(0));
                assert_eq!(node.borrow().times[2], time);
                assert_eq!(stat(&mut v, "a", "wios="), 2);
                let event = v.read(notify, 4096).unwrap();
                assert_eq!(event.len(), 16);
                assert_eq!(v.read(notify, 4096), Err(Errno(11)));
            }
            assert_eq!(std::fs::read(&sidecar).unwrap(), original_sidecar);
            assert_eq!(stat(&mut v, "b", "wios="), 0);
            let mut n = node.borrow_mut();
            let Content::File(data) = &mut n.content else {
                panic!("original file")
            };
            assert!(data.begin_transaction().unwrap().is_ok());
        }
        let reopened = Vfs::open_disk(&store.0, Default::default()).unwrap();
        assert_eq!(
            reopened
                .get_xattr(AT_FDCWD, Some(b"/file"), true, file_caps::NAME)
                .unwrap(),
            expected
        );
    }
}

#[test]
fn cancelling_before_sidecar_admission_changes_no_capability_or_timestamp() {
    let store = Store::new();
    let (mut v, fd, node) = fixture(&store);
    let time = node.borrow().times;
    let inode = node.borrow().inode;
    write(&mut v, b"/sys/fs/cgroup/a/io.max", b"253:1 wbps=1");
    let task = v.cgroup_task(1).unwrap();
    let _scope = task.resource_scope();
    let work = waiting(v.path_queries().namespace_work(xattr(
        fd,
        file_caps::NAME,
        caps(capabilities::SETUID),
        1,
    )));
    assert_eq!(node.borrow().file_caps().unwrap(), None);
    let sidecar = store.0.join("objects").join(format!("{inode:016x}.cap"));
    assert!(!sidecar.exists());
    assert!(!sidecar.with_extension("new").exists());
    assert!(!store.0.join("manifest.new").exists());
    drop(work);
    assert_eq!(node.borrow().times, time);
    assert_eq!(stat(&mut v, "a", "wios="), 0);
    let mut n = node.borrow_mut();
    let Content::File(data) = &mut n.content else {
        panic!("original file")
    };
    assert!(data.begin_transaction().unwrap().is_ok());
}

#[test]
fn a_capability_rollback_wait_retains_the_original_error_and_does_not_republish_the_new_grant() {
    let store = Store::new();
    let (mut v, fd, node) = fixture(&store);
    let old = caps(capabilities::SETGID);
    v.set_xattr(fd as i32, None, true, file_caps::NAME, Some(&old), 0)
        .unwrap();
    let old_time = node.borrow().times[2];
    let inode = node.borrow().inode;
    let sidecar = store.0.join("objects").join(format!("{inode:016x}.cap"));
    let old_sidecar = std::fs::read(&sidecar).unwrap();
    crate::storage::force_checkpoint_for_test(&v, &store.0);
    let manifest = store.0.join("manifest");
    let saved = store.0.join("manifest.saved");
    // A real native rename error occurs after the replacement manifest was
    // written and synchronized. It consumes IO and leaves rollback to resume.
    std::fs::rename(&manifest, &saved).unwrap();
    std::fs::create_dir(&manifest).unwrap();
    write(&mut v, b"/sys/fs/cgroup/a/io.max", b"253:1 wiops=1");
    let task = v.cgroup_task(1).unwrap();
    let scope = task.resource_scope();
    let work = waiting(v.path_queries().namespace_work(xattr(
        fd,
        file_caps::NAME,
        caps(capabilities::SETUID),
        2,
    )));
    assert_eq!(stat(&mut v, "a", "wios="), 1);
    drop(scope);
    write(&mut v, b"/sys/fs/cgroup/b/cgroup.procs", b"1");
    let _other = task.resource_scope();
    write(&mut v, b"/sys/fs/cgroup/a/io.max", b"253:1 wiops=max");
    write(&mut v, b"/sys/fs/cgroup/a/io.max", b"253:1 wiops=1");
    let work = waiting(work);
    assert_eq!(stat(&mut v, "a", "wios="), 2);
    assert!(!store.0.join("manifest.new").exists());
    assert_ne!(std::fs::read(&sidecar).unwrap(), old_sidecar);
    std::fs::remove_dir(&manifest).unwrap();
    std::fs::rename(saved, &manifest).unwrap();
    write(&mut v, b"/sys/fs/cgroup/a/io.max", b"253:1 wiops=max");
    write(&mut v, b"/sys/fs/cgroup/a/io.max", b"253:1 wiops=1");
    assert_eq!(finish(work), Err(Errno(if cfg!(windows) { 13 } else { 5 })));
    assert_eq!(
        v.get_xattr(fd as i32, None, true, file_caps::NAME).unwrap(),
        old
    );
    assert_eq!(node.borrow().times[2], old_time);
    assert_eq!(std::fs::read(&sidecar).unwrap(), old_sidecar);
    assert_eq!(stat(&mut v, "a", "wios="), 3);
    assert_eq!(stat(&mut v, "b", "wios="), 0);
}

#[test]
fn first_disk_charge_is_shared_and_registration_cannot_cancel_growth() {
    let dir = Store::new();
    let disk = DiskStore::open(&dir.0, None).unwrap();
    let FileData::Plain(file) = disk.create(73).unwrap() else {
        unreachable!()
    };
    file.write_at(0, b"start").unwrap();
    assert_eq!(disk.used.load(Ordering::Relaxed), 0);
    let barrier = std::sync::Barrier::new(8);
    std::thread::scope(|s| {
        for _ in 0..8 {
            s.spawn(|| {
                barrier.wait();
                file.register_storage();
            });
        }
    });
    let (backing, _) = file.disk_source().unwrap();
    assert_eq!(disk.used.load(Ordering::Relaxed), 5);
    let growth = backing.account().unwrap().grow(89).unwrap().unwrap();
    file.register_storage();
    assert_eq!(disk.used.load(Ordering::Relaxed), 89);
    drop(growth);
    assert_eq!(disk.used.load(Ordering::Relaxed), 5);
    file.truncate(2).unwrap();
    drop(file);
    assert_eq!(disk.used.load(Ordering::Relaxed), 2);
    drop(backing);
    assert_eq!(disk.used.load(Ordering::Relaxed), 0);
}

#[test]
fn failed_sidecar_removal_keeps_retirement_until_reuse_can_commit() {
    let dir = Store::new();
    let disk = DiskStore::open(&dir.0, None).unwrap();
    let path = disk.object_path(74);
    let sidecar = path.with_extension("cap");
    let original = disk.create(74).unwrap();
    assert!(matches!(disk.create(74), Err(Errno(17))));
    drop(original);
    std::fs::create_dir(&sidecar).unwrap();
    assert!(disk.create(74).is_err());
    assert!(disk.objects.contains(74) && path.is_file());
    std::fs::remove_dir(&sidecar).unwrap();
    std::fs::write(&sidecar, b"old").unwrap();
    let replacement = disk.create(74).unwrap();
    assert!(!disk.objects.contains(74) && !sidecar.exists());
    std::fs::write(&sidecar, b"new").unwrap();
    {
        let _transaction = disk.checkpoint.acquire().unwrap();
        disk.objects.sweep(|ino| disk.remove_object(ino)).unwrap();
    }
    assert!(path.is_file());
    assert_eq!(std::fs::read(&sidecar).unwrap(), b"new");
    assert_eq!(disk.objects.files().len(), 1);
    drop(replacement);
    assert!(disk.objects.files().is_empty());
}

#[test]
fn final_close_and_retry_do_not_double_remove_or_retain_live_files() {
    let dir = Store::new();
    let disk = DiskStore::open(&dir.0, None).unwrap();
    let first = disk.create(75).unwrap();
    let second = disk.create(76).unwrap();
    let pins = disk.objects.files();
    drop(first);
    assert!(!disk.objects.pending());
    drop(pins);
    let _transaction = disk.checkpoint.acquire().unwrap();
    let second = core::cell::RefCell::new(Some(second));
    disk.objects
        .sweep(|ino| {
            assert_eq!(ino, 75);
            drop(second.borrow_mut().take());
            disk.remove_object(ino)
        })
        .unwrap();
    assert!(disk.objects.contains(76) && !disk.objects.contains(75));
    assert!(!disk.object_path(75).exists() && disk.object_path(76).exists());
    disk.objects.sweep(|ino| disk.remove_object(ino)).unwrap();
    assert!(!disk.objects.pending() && !disk.object_path(76).exists());
}

#[test]
fn provider_and_path_open_share_the_original_volume_and_recovery_rules() {
    let dir = Store::new();
    let attach = || Vfs::open_store(native_store::attach(&dir.0)?, DiskOptions::default());
    let mut v = attach().unwrap();
    assert!(v.fs.borrow().disk.as_ref().unwrap().root.is_none());
    v.import_reader(b"/one", &mut &b"provider bytes"[..], true)
        .unwrap();
    v.sync().unwrap();
    assert!(matches!(
        Vfs::open_disk(&dir.0, Default::default()),
        Err(Errno(16))
    ));
    drop(v);

    let mut native = Vfs::open_disk(&dir.0, Default::default()).unwrap();
    assert_eq!(native.executable(b"/one").unwrap(), b"provider bytes");
    native
        .import_reader(b"/two", &mut &b"native bytes"[..], true)
        .unwrap();
    native.sync().unwrap();
    drop(native);

    // A bad directory entry must block *all* garbage collection, regardless
    // of enumeration order. Only the exact staging grammar is reclaimable.
    let entries = dir.0.join("objects");
    let orphan = entries.join("0000000000000001.abcdef1234567890.old");
    let invalid = entries.join("0000000000000002.ABCDEF1234567890.old");
    fs::write(&orphan, b"abandoned").unwrap();
    fs::write(&invalid, b"not a generated name").unwrap();
    assert!(matches!(attach(), Err(Errno(22))));
    assert_eq!(fs::read(&orphan).unwrap(), b"abandoned");
    assert_eq!(fs::read(&invalid).unwrap(), b"not a generated name");
    fs::remove_file(invalid).unwrap();
    let restored = attach().unwrap();
    assert!(!orphan.exists());
    assert_eq!(restored.executable(b"/one").unwrap(), b"provider bytes");
    assert_eq!(restored.executable(b"/two").unwrap(), b"native bytes");
}

pub(super) mod physical {
    use super::*;
    use provider::{device::*, Stage};
    use trames_shared::io::{Seek, SeekFrom};
    pub(in crate::storage) struct Local(pub(in crate::storage) Device);
    impl Channel for Local {
        fn max_payload(&self) -> usize {
            127
        }
        fn exchange(&self, request: Request, payload: Payload<'_>) -> Result<[u64; 3]> {
            let mut staging;
            let buf = match payload {
                Payload::None => &mut [][..],
                Payload::Read(buf) | Payload::Exchange(buf) => buf,
                Payload::Write(buf) => {
                    staging = buf.to_vec();
                    &mut staging
                }
            };
            assert!(buf.len() <= self.max_payload());
            let mut packet = Packet {
                request,
                length: buf.len() as u64,
                ..Default::default()
            };
            self.0.submit(&mut packet, buf);
            match packet.error {
                0 => Ok(packet.reply),
                code => Err(Errno(code as u32)),
            }
        }
    }
    fn remote(dir: &Store, create: bool) -> Result<Remote> {
        Remote::attach(Arc::new(Local(Device::open(&dir.0, None, create)?)), create)
    }
    #[test]
    fn recovery_orders_grant_writes_and_never_retries_a_lost_directory_reply() {
        use core::sync::atomic::{AtomicUsize, Ordering::Relaxed};
        struct Interrupted {
            local: Local,
            phase: AtomicUsize,
            inode: u64,
        }
        impl Channel for Interrupted {
            fn max_payload(&self) -> usize {
                self.local.max_payload()
            }
            fn exchange(&self, r: Request, payload: Payload<'_>) -> Result<[u64; 3]> {
                let reply = self.local.exchange(r, payload)?;
                match r.sync_target() {
                    Some(Some(Key::Grant(i))) if i == self.inode => {
                        assert_eq!(self.phase.fetch_add(1, Relaxed), 0);
                    }
                    Some(None) => {
                        assert_eq!(self.phase.fetch_add(1, Relaxed), 1);
                        return Err(Errno(5));
                    }
                    _ => {}
                }
                Ok(reply)
            }
        }
        let dir = Store::new();
        let mut v = Vfs::open_disk(&dir.0, Default::default()).unwrap();
        v.import_file(b"/note", b"data".to_vec()).unwrap();
        v.sync().unwrap();
        let inode = v.node(b"/note").unwrap().borrow().inode;
        drop(v);
        let temp = dir.0.join("manifest.new");
        let grant = dir.0.join(format!("objects/{inode:016x}.cap"));
        let mut caps = [0; 20];
        caps[..4].copy_from_slice(&0x0200_0001u32.to_le_bytes());
        fs::write(&grant, caps).unwrap();
        fs::write(&temp, b"incomplete").unwrap();
        let channel = Arc::new(Interrupted {
            local: Local(Device::open(&dir.0, None, false).unwrap()),
            phase: AtomicUsize::new(0),
            inode,
        });
        let disk = Remote::attach(channel.clone(), false).unwrap();
        assert!(matches!(
            Vfs::open_store(Box::new(disk), Default::default()),
            Err(Errno(5))
        ));
        assert_eq!(channel.phase.load(Relaxed), 2);
        assert_eq!(channel.local.0.open_handles(), 0);
        assert!(!temp.exists());
        assert_eq!(fs::read(grant).unwrap().len(), 64);
        drop(channel);
        let reopen = || Vfs::open_store(Box::new(remote(&dir, false)?), Default::default());
        fs::create_dir(&temp).unwrap();
        assert!(matches!(reopen(), Err(Errno(22))));
        assert!(temp.is_dir());
        fs::remove_dir(&temp).unwrap();
        let mut v = reopen().unwrap();
        let fd = v.open_at(AT_FDCWD, b"/note", 0, 0).unwrap();
        assert_eq!(v.read(fd, 16).unwrap(), b"data");
        v.close(fd).unwrap();
        assert_eq!(
            v.get_xattr(AT_FDCWD, Some(b"/note"), true, file_caps::NAME)
                .unwrap(),
            caps
        );
    }

    #[test]
    fn private_journal_name_and_cursor_survive_append_abort_reset_and_reopen() {
        for missing in [false, true] {
            let dir = Store::new();
            let mut v = Vfs::open_disk(&dir.0, Default::default()).unwrap();
            v.import_file(b"/data", b"contents".to_vec()).unwrap();
            v.sync().unwrap();
            drop(v);
            let path = dir.0.join("manifest.wal");
            if missing {
                fs::remove_file(&path).unwrap();
            }
            let mut v = Vfs::open_store(Box::new(remote(&dir, false).unwrap()), Default::default())
                .unwrap();
            let fd = v.open_at(AT_FDCWD, b"/data", 2, 0).unwrap();
            let disk = v.fs.borrow().disk.clone().unwrap();
            disk.take_sync_trace();
            v.chmod_fd(fd, 0o600).unwrap();
            v.sync_fd(fd, false).unwrap();
            let expected: &[&str] = if missing {
                &["wal", "directory"]
            } else {
                &["wal"]
            };
            assert_eq!(disk.take_sync_trace(), expected);
            let before = fs::read(&path).unwrap();
            assert!(!before.is_empty());
            disk.wal_failures.store(1, Ordering::Relaxed);
            assert_eq!(v.chmod_fd(fd, 0o620), Err(Errno(5)));
            assert_eq!(fs::read(&path).unwrap(), before);
            v.chmod_fd(fd, 0o640).unwrap();
            v.sync_fd(fd, false).unwrap();
            let appended = fs::read(&path).unwrap();
            assert!(appended.starts_with(&before) && appended.len() > before.len());
            assert_eq!(disk.take_sync_trace(), ["wal"]);
            v.sync().unwrap();
            assert!(fs::read(&path).unwrap().is_empty());
            v.chmod_fd(fd, 0o644).unwrap();
            v.sync_fd(fd, false).unwrap();
            assert!(fs::read(&path).unwrap().starts_with(journal::MAGIC));
            drop(disk);
            drop(v);
            let v = Vfs::open_disk(&dir.0, Default::default()).unwrap();
            assert_eq!(v.node(b"/data").unwrap().borrow().mode & 0o777, 0o644);
        }
    }

    #[test]
    fn full_volume_preserves_cached_bytes_and_truncate_refunds_across_boots() {
        let dir = Store::new();
        let r = remote(&dir, true).unwrap();
        let mut v = Vfs::open_store(Box::new(r.clone()), Default::default()).unwrap();
        v.set_storage_limits(StorageLimits {
            file_bytes: 8,
            ..StorageLimits::disk()
        })
        .unwrap();
        let fd = v.open_at(AT_FDCWD, b"/note", 0x42, 0o600).unwrap();
        v.write(fd, b"x\n").unwrap();
        v.truncate_fd(fd, 8).unwrap();
        v.close(fd).unwrap();
        v.sync().unwrap();
        r.publish_install().unwrap();
        drop(v);
        let mut v =
            Vfs::open_store(Box::new(remote(&dir, false).unwrap()), Default::default()).unwrap();
        let fd = v.open_at(AT_FDCWD, b"/note", 2, 0).unwrap();
        let before = b"x\n\0\0\0\0\0\0";
        assert_eq!(v.pread(fd, 16, 0).unwrap(), before);
        assert_eq!(v.pwrite(fd, b"refused", 8), Err(Errno(28)));
        assert_eq!(v.pread(fd, 16, 0).unwrap(), before);
        v.truncate_fd(fd, 2).unwrap();
        assert_eq!(v.pwrite(fd, b"ok\n", 2), Ok(3));
        v.close(fd).unwrap();
        v.sync().unwrap();
        drop(v);
        let mut v = Vfs::open_disk(&dir.0, Default::default()).unwrap();
        assert_eq!(v.allocated_bytes(), 5);
        let fd = v.open_at(AT_FDCWD, b"/note", 0, 0).unwrap();
        assert_eq!(v.read(fd, 16).unwrap(), b"x\nok\n");
    }

    #[test]
    fn unpinned_io_and_mixed_metadata_allow_reentry() {
        use provider::Single;
        let dir = Store::new();
        let disk = remote(&dir, true).unwrap();
        for ino in 1..=13 {
            if ino == 6 {
                continue;
            }
            drop(disk.create_object(ino).unwrap());
            assert_eq!(disk.single(ino, Single::Write(ino, b"xyz")), Ok(3));
            disk.single(ino, Single::Sync(ino % 2 == 0)).unwrap();
        }
        let mut seen = 0;
        disk.data_info(&mut (1..=13), &mut |ino, info| {
            seen += 1;
            assert_eq!(ino, seen);
            if ino == 6 {
                assert!(info.is_none());
            } else {
                assert_eq!(info.unwrap().length, ino + 3);
                let mut buf = [0; 5];
                assert_eq!(disk.single(ino, Single::Read(ino, &mut buf)), Ok(3));
                assert_eq!(&buf[..3], b"xyz");
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(seen, 13);
        assert_eq!(disk.single(6, Single::Write(0, b"missing")), Err(Errno(2)));
        assert!(disk.info(Key::Data(6)).unwrap().is_none());
    }

    #[test]
    fn private_store_lease_follows_handles_and_preserves_deleted_data() {
        let dir = Store::new();
        assert!(matches!(remote(&dir, false), Err(Errno(2))));
        let r = remote(&dir, true).unwrap();
        let w = r.create_object(12).unwrap();
        assert!(matches!(r.create_object(12), Err(Errno(17))));
        w.write_at(b"tail", 1024 * 1024).unwrap();
        let f = r.open_object(12, false).unwrap();
        assert_eq!(host_errno(f.write_at(b"x", 0).unwrap_err()), Errno(9));
        assert_eq!(host_errno(f.set_len(0).unwrap_err()), Errno(9));
        assert_eq!(f.reserve(0, 1), Err(Errno(9)));
        w.sync_range(0, 0, 0).unwrap();
        w.sync(true).unwrap();
        assert!(w.blocks().unwrap() > 0);
        let backup = Key::Staged(12, 7, Stage::Old);
        r.link(Key::Data(12), backup).unwrap();
        r.remove(Key::Data(12)).unwrap();
        r.rename(backup, Key::Data(13)).unwrap();
        assert_eq!(
            r.info(Key::Data(13)).unwrap().unwrap().length,
            1024 * 1024 + 4
        );
        r.remove(Key::Data(13)).unwrap();
        assert!(r.info(Key::Data(13)).unwrap().is_none());
        drop((w, r));
        assert!(matches!(remote(&dir, true), Err(Errno(16))));
        let mut bytes = [0; 5];
        assert_eq!(f.read_at(&mut bytes, 1024 * 1024 - 1).unwrap(), 5);
        assert_eq!(&bytes, b"\0tail");
        drop(f);
        Vfs::reset_disk(&dir.0).unwrap();
        assert!(remote(&dir, true).is_ok());
    }
    #[test]
    fn metadata_and_directory_windows_end_inline_and_cancel_on_failure() {
        use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
        struct Windows {
            local: Local,
            calls: AtomicUsize,
            corrupt: AtomicBool,
        }
        impl Channel for Windows {
            fn max_payload(&self) -> usize {
                self.local.max_payload()
            }
            fn exchange(&self, request: Request, payload: Payload<'_>) -> Result<[u64; 3]> {
                self.calls.fetch_add(1, Relaxed);
                let mut reply = self.local.exchange(request, payload)?;
                if self.corrupt.swap(false, Relaxed) {
                    assert_ne!(reply[1], 0);
                    reply[0] -= 1;
                }
                Ok(reply)
            }
        }
        let dir = Store::new();
        let channel = Arc::new(Windows {
            local: Local(Device::open(&dir.0, None, true).unwrap()),
            calls: AtomicUsize::new(0),
            corrupt: AtomicBool::new(false),
        });
        let disk = Remote::attach(channel.clone(), true).unwrap();
        assert_eq!(channel.calls.swap(0, Relaxed), 1);
        assert_eq!(disk.metadata(Key::Journal).unwrap(), None);
        assert_eq!(channel.calls.swap(0, Relaxed), 1);
        let mut log = disk.record(Key::Journal).unwrap();
        for n in [0, 1, 126, 127, 128, 254, 255, 2049] {
            let bytes: Vec<_> = (0..n).map(|i| i as u8).collect();
            log.set_len(0).unwrap();
            log.seek(SeekFrom::Start(0)).unwrap();
            log.write_all(&bytes).unwrap();
            channel.calls.store(0, Relaxed);
            assert_eq!(disk.metadata(Key::Journal).unwrap(), Some(bytes));
            assert_eq!(
                channel.calls.load(Relaxed),
                (n as usize).div_ceil(127).max(1)
            );
        }
        drop(log);
        channel.calls.store(0, Relaxed);
        channel.corrupt.store(true, Relaxed);
        assert_eq!(disk.metadata(Key::Journal), Err(Errno(5)));
        assert_eq!(channel.calls.swap(0, Relaxed), 2, "cancel truncated window");
        assert_eq!(channel.local.0.open_handles(), 0);
        for n in 0usize..=11 {
            if n != 0 {
                drop(disk.create_object(n as u64).unwrap());
            }
            channel.calls.store(0, Relaxed);
            let mut seen = Vec::new();
            disk.visit(&mut |key| {
                let Key::Data(id) = key else { panic!() };
                seen.push(id);
                Ok(())
            })
            .unwrap();
            seen.sort_unstable();
            assert_eq!(seen, (1..=n as u64).collect::<Vec<_>>());
            assert_eq!(channel.calls.load(Relaxed), n.div_ceil(5).max(1));
            assert_eq!(channel.local.0.open_handles(), 0);
        }
        channel.calls.store(0, Relaxed);
        assert_eq!(disk.visit(&mut |_| Err(Errno(12))), Err(Errno(12)));
        assert_eq!(channel.calls.load(Relaxed), 2, "cancel interrupted visit");
        assert_eq!(channel.local.0.open_handles(), 0);
    }

    #[test]
    fn records_retain_position_and_directory_batches_allow_reentry() {
        let dir = Store::new();
        let r = remote(&dir, true).unwrap();
        let mut wal = r.record(Key::Journal).unwrap();
        wal.write_all(b"abc").unwrap();
        assert_eq!(wal.seek(SeekFrom::End(-1)).unwrap(), 2);
        assert_eq!(wal.stream_position().unwrap(), 2);
        wal.set_len(2).unwrap();
        wal.write_all(b"d").unwrap();
        wal.flush().unwrap();
        wal.sync_all().unwrap();
        drop(wal);
        let mut bytes = Vec::new();
        r.read(Key::Journal)
            .unwrap()
            .read_to_end(&mut bytes)
            .unwrap();
        assert_eq!(bytes, b"abd");
        for i in 0..165 {
            drop(r.record(Key::PendingGrant(i)).unwrap());
        }
        let mut found = alloc::collections::BTreeSet::new();
        r.visit(&mut |key| {
            let Key::PendingGrant(i) = key else { panic!() };
            assert!(found.insert(i));
            assert_eq!(r.info(key)?.unwrap().length, 0);
            Ok(())
        })
        .unwrap();
        assert_eq!(found.len(), 165);
        assert_eq!(r.visit(&mut |_| Err(Errno(12))), Err(Errno(12)));
        drop(r);
        assert!(matches!(remote(&dir, true), Err(Errno(22))));
    }
    #[test]
    fn incomplete_install_requires_explicit_reset_even_before_the_first_checkpoint() {
        for checkpoint in [false, true] {
            let dir = Store::new();
            let r = remote(&dir, true).unwrap();
            assert_eq!(r.clone().publish_install(), Err(Errno(22)));
            assert_eq!(Vfs::reset_disk(&dir.0), Err(Errno(16)));
            if checkpoint {
                let mut v = Vfs::open_store(Box::new(r.clone()), Default::default()).unwrap();
                let result: Result<()> = v.populate_staged(|v| {
                    v.import_reader(b"/partial", &mut &b"bytes"[..], true)?;
                    Err(Errno(28))
                });
                assert_eq!(result, Err(Errno(28)));
            }
            drop(r);
            assert!(dir.0.join("manifest.install").is_file());
            assert!(!dir.0.join("manifest").exists());
            assert!(matches!(remote(&dir, false), Err(Errno(22))));
            assert!(matches!(remote(&dir, true), Err(Errno(22))));
            assert!(matches!(
                Vfs::open_disk(&dir.0, Default::default()),
                Err(Errno(22))
            ));
            assert!(!dir.0.join("manifest").exists());
            Vfs::reset_disk(&dir.0).unwrap();
            assert!(remote(&dir, true).is_ok());
        }
    }
    #[test]
    fn install_grant_is_checked_and_never_replaces_a_live_manifest() {
        let dir = Store::new();
        let channel = Arc::new(Local(Device::open(&dir.0, None, true).unwrap()));
        assert!(matches!(
            Remote::attach(channel.clone(), false),
            Err(Errno(71))
        ));
        let r = Remote::attach(channel, true).unwrap();
        let _v = Vfs::open_store(Box::new(r.clone()), Default::default()).unwrap();
        let live = dir.0.join("manifest");
        fs::write(&live, b"preserve").unwrap();
        assert_eq!(r.publish_install(), Err(Errno(17)));
        assert_eq!(fs::read(live).unwrap(), b"preserve");
    }
    #[test]
    fn concurrent_private_opens_publish_one_compatible_lease_without_waiting_on_io() {
        use core::time::Duration;
        use core::{sync::atomic::AtomicUsize, sync::atomic::Ordering::Relaxed};
        use std::{sync::mpsc, sync::Mutex};

        struct Gate {
            device: Local,
            opens: AtomicUsize,
            entered: mpsc::Sender<()>,
            release: Mutex<mpsc::Receiver<()>>,
        }
        impl Channel for Gate {
            fn max_payload(&self) -> usize {
                self.device.max_payload()
            }
            fn exchange(&self, request: Request, payload: Payload<'_>) -> Result<[u64; 3]> {
                if request.reopens_object() && self.opens.fetch_add(1, Relaxed) == 0 {
                    self.entered.send(()).unwrap();
                    self.release
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(5))
                        .unwrap();
                }
                self.device.exchange(request, payload)
            }
        }
        for (first_write, second_write) in
            [(false, false), (false, true), (true, false), (true, true)]
        {
            let dir = Store::new();
            let (entered, waiting) = mpsc::channel();
            let (release, resume) = mpsc::channel();
            let gate = Arc::new(Gate {
                device: Local(Device::open(&dir.0, None, true).unwrap()),
                opens: AtomicUsize::new(0),
                entered,
                release: Mutex::new(resume),
            });
            let store =
                DiskStore::from_provider(Box::new(Remote::attach(gate.clone(), true).unwrap()));
            let data = store.create(17).unwrap();
            let (backing, _) = data.disk_source().unwrap();
            drop(backing.handle(true).unwrap());
            assert_eq!(gate.opens.load(Relaxed), 0, "lost creation lease");
            let peer = backing.clone();
            let first = std::thread::spawn(move || peer.handle(first_write));
            waiting.recv_timeout(Duration::from_secs(5)).unwrap();
            let (publish, published) = mpsc::channel();
            let peer = backing.clone();
            let second =
                std::thread::spawn(move || publish.send(peer.handle(second_write)).unwrap());
            let received = published.recv_timeout(Duration::from_secs(2));
            release.send(()).unwrap();
            let a = first.join().unwrap().unwrap();
            second.join().unwrap();
            let b = received
                .expect("second opener blocked on provider I/O")
                .unwrap();
            // An existing writer can serve a reader. A read-only lease
            // must never be used for a later writable description.
            assert_eq!(Arc::ptr_eq(&a, &b), !first_write || second_write);
            assert!(Arc::ptr_eq(
                &backing.handle(false).unwrap(),
                if first_write { &a } else { &b }
            ));
            let writer = backing.handle(true).unwrap();
            if first_write || second_write {
                assert!(Arc::ptr_eq(&writer, if first_write { &a } else { &b }));
            } else {
                assert!(!Arc::ptr_eq(&writer, &a));
            }
            drop((a, b, writer));
            let before = gate.opens.load(Relaxed);
            drop(backing.handle(false).unwrap());
            assert_eq!(gate.opens.load(Relaxed), before + 1);
        }
    }
    #[test]
    fn private_descriptions_pin_the_inode_across_rename_unlink_and_reuse() {
        use core::sync::atomic::{AtomicUsize, Ordering::Relaxed};
        struct Count(Local, AtomicUsize);
        impl Channel for Count {
            fn max_payload(&self) -> usize {
                self.0.max_payload()
            }
            fn exchange(&self, request: Request, payload: Payload<'_>) -> Result<[u64; 3]> {
                self.1.fetch_add(1, Relaxed);
                self.0.exchange(request, payload)
            }
        }
        let dir = Store::new();
        {
            let disk = remote(&dir, true).unwrap();
            let mut v = Vfs::open_store(Box::new(disk.clone()), Default::default()).unwrap();
            v.import_reader(b"/file", &mut &b"old"[..], true).unwrap();
            v.sync().unwrap();
            disk.publish_install().unwrap();
        }
        let channel = Arc::new(Count(
            Local(Device::open(&dir.0, None, false).unwrap()),
            AtomicUsize::new(0),
        ));
        let disk = Remote::attach(channel.clone(), false).unwrap();
        let mut v = Vfs::open_store(Box::new(disk), Default::default()).unwrap();
        let expected = v.stat_at(AT_FDCWD, b"/file").unwrap();
        let calls = channel.1.load(Relaxed);
        v.sync().unwrap();
        assert_eq!(channel.1.load(Relaxed), calls, "republished a clean volume");
        for flags in [0, 1, 2] {
            let fd = v.open_at(AT_FDCWD, b"/file", flags, 0).unwrap();
            assert_eq!(v.stat_fd(fd).unwrap(), expected);
            v.close(fd).unwrap();
        }
        assert_eq!(channel.1.load(Relaxed), calls);
        let fd = v.open_at(AT_FDCWD, b"/file", 2, 0).unwrap();
        v.rename_at(AT_FDCWD, b"/file", AT_FDCWD, b"/renamed", 0)
            .unwrap();
        v.unlink_at(AT_FDCWD, b"/renamed", false).unwrap();
        let other = v.open_at(AT_FDCWD, b"/file", 0x42, 0o600).unwrap();
        assert_eq!(v.pwrite(other, b"new", 0), Ok(3));
        v.sync().unwrap();
        assert_eq!(v.pread(fd, 3, 0).unwrap(), b"old");
        assert_eq!(v.pwrite(fd, b"OLD", 0), Ok(3));
        assert_eq!(v.pread(fd, 3, 0).unwrap(), b"OLD");
        v.close(fd).unwrap();
        assert_eq!(v.pread(other, 3, 0).unwrap(), b"new");
        v.close(other).unwrap();
    }

    #[test]
    fn late_allocation_reports_and_failed_queries_cannot_poison_metadata() {
        use core::time::Duration;
        use core::{
            sync::atomic::AtomicBool, sync::atomic::AtomicUsize, sync::atomic::Ordering::Relaxed,
        };
        use std::{sync::mpsc, sync::Mutex};
        struct Gate {
            device: Local,
            calls: AtomicUsize,
            fail: AtomicBool,
            delay: AtomicBool,
            entered: mpsc::Sender<()>,
            resume: Mutex<mpsc::Receiver<()>>,
        }
        impl Channel for Gate {
            fn max_payload(&self) -> usize {
                self.device.max_payload()
            }
            fn exchange(&self, request: Request, payload: Payload<'_>) -> Result<[u64; 3]> {
                self.calls.fetch_add(1, Relaxed);
                if self.fail.swap(false, Relaxed) {
                    return Err(Errno(5));
                }
                let reply = self.device.exchange(request, payload);
                if self.delay.swap(false, Relaxed) {
                    self.entered.send(()).unwrap();
                    self.resume
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(5))
                        .unwrap();
                }
                reply
            }
        }
        let dir = Store::new();
        let (entered, waiting) = mpsc::channel();
        let (release, resume) = mpsc::channel();
        let gate = Arc::new(Gate {
            device: Local(Device::open(&dir.0, None, true).unwrap()),
            calls: AtomicUsize::new(0),
            fail: AtomicBool::new(false),
            delay: AtomicBool::new(false),
            entered,
            resume: Mutex::new(resume),
        });
        let store = DiskStore::from_provider(Box::new(Remote::attach(gate.clone(), true).unwrap()));
        let data = store.create(17).unwrap();
        let (backing, _) = data.disk_source().unwrap();
        let _lease = backing.handle(true).unwrap();
        let check_refresh = || {
            let previous = gate.calls.load(Relaxed);
            let blocks = data.blocks().unwrap();
            assert_eq!(gate.calls.load(Relaxed), previous + 1);
            assert_eq!(data.blocks(), Ok(blocks));
            assert_eq!(gate.calls.load(Relaxed), previous + 1);
        };
        gate.fail.store(true, Relaxed);
        assert_eq!(data.blocks(), Err(Errno(5)));
        check_refresh();
        data.write_at(0, &[1; 4096]).unwrap();
        check_refresh();
        data.sync(false).unwrap();
        gate.delay.store(true, Relaxed);
        let late = std::thread::spawn(move || backing.blocks());
        waiting.recv_timeout(Duration::from_secs(5)).unwrap();
        data.truncate(0).unwrap();
        release.send(()).unwrap();
        late.join().unwrap().unwrap();
        check_refresh();
        let _ = data.reserve_keep_size(0, 8192);
        check_refresh();
        gate.fail.store(true, Relaxed);
        assert!(data.write_at(0, b"x").is_err());
        check_refresh();
    }
    #[test]
    fn import_keeps_one_lease_and_clean_filesystem_sync_does_not_reopen_objects() {
        use core::sync::atomic::{AtomicUsize, Ordering::Relaxed};
        struct Counter(Local, AtomicUsize);
        impl Channel for Counter {
            fn max_payload(&self) -> usize {
                self.0.max_payload()
            }
            fn exchange(&self, request: Request, payload: Payload<'_>) -> Result<[u64; 3]> {
                if request.reopens_object() {
                    self.1.fetch_add(1, Relaxed);
                }
                self.0.exchange(request, payload)
            }
        }
        let dir = Store::new();
        let channel = Arc::new(Counter(
            Local(Device::open(&dir.0, None, true).unwrap()),
            AtomicUsize::new(0),
        ));
        let disk = Remote::attach(channel.clone(), true).unwrap();
        let mut v = Vfs::open_store(Box::new(disk.clone()), Default::default()).unwrap();
        let bytes = vec![42; 3 * 65536 + 7];
        v.import_reader(b"/many", &mut bytes.as_slice(), true)
            .unwrap();
        assert_eq!(channel.1.load(Relaxed), 0);
        v.sync().unwrap();
        disk.publish_install().unwrap();
        channel.1.store(0, Relaxed);
        v.sync().unwrap();
        assert_eq!(channel.1.load(Relaxed), 0);
        let image = v.executable_file_at(AT_FDCWD, b"/many", 0).unwrap();
        let mut reader = ExecutableRead::new(image).unwrap();
        assert_eq!(reader.read_range(0..4096).unwrap().unwrap(), bytes[..4096]);
        assert_eq!(
            reader.read_range(4096..bytes.len()).unwrap().unwrap(),
            bytes[4096..]
        );
        assert_eq!(channel.1.swap(0, Relaxed), 1);
        drop(reader);
        // Opening alone is local. An explicit sync and the first sync
        // following a write must still reach the device.
        let fd = v.open_at(AT_FDCWD, b"/many", 2, 0).unwrap();
        assert_eq!(channel.1.load(Relaxed), 0);
        v.sync_fd(fd, false).unwrap();
        assert_ne!(channel.1.load(Relaxed), 0);
        assert_eq!(v.pwrite(fd, b"new", 0).unwrap(), 3);
        v.close(fd).unwrap();
        channel.1.store(0, Relaxed);
        v.sync().unwrap();
        assert_ne!(channel.1.load(Relaxed), 0);
        channel.1.store(0, Relaxed);
        v.sync().unwrap();
        assert_eq!(channel.1.load(Relaxed), 0);
        drop(v);
        drop(channel);
        let native = Vfs::open_disk(&dir.0, Default::default()).unwrap();
        let mut expected = bytes;
        expected[..3].copy_from_slice(b"new");
        assert_eq!(native.executable(b"/many").unwrap(), expected);
    }

    #[test]
    fn original_vfs_reopens_remote_store_in_both_directions() {
        let dir = Store::new();
        let open = |create| Vfs::open_store(Box::new(remote(&dir, create)?), Default::default());
        let r = remote(&dir, true).unwrap();
        let mut v = Vfs::open_store(Box::new(r.clone()), Default::default()).unwrap();
        let data: Vec<_> = (0..131073).map(|i| (i % 251) as u8).collect();
        assert!(v.capacity().volume_total_bytes.is_some());
        let fd = v.open_at(AT_FDCWD, b"/large", 0x42, 0o600).unwrap();
        assert_eq!(v.pwrite(fd, &data, 0).unwrap(), data.len());
        assert_eq!(v.pread(fd, data.len(), 0).unwrap(), data);
        v.close(fd).unwrap();
        v.import_reader(b"/one", &mut &b"guest"[..], true).unwrap();
        v.sync().unwrap();
        assert!(!dir.0.join("manifest").exists());
        r.clone().publish_install().unwrap();
        assert_eq!(r.publish_install(), Err(Errno(17)));
        assert!(!dir.0.join("manifest.install").exists());
        drop(v);
        assert!(matches!(open(true), Err(Errno(17))));
        assert_eq!(
            remote(&dir, false).unwrap().publish_install(),
            Err(Errno(17))
        );
        let mut native = Vfs::open_disk(&dir.0, Default::default()).unwrap();
        assert_eq!(native.executable(b"/one").unwrap(), b"guest");
        native
            .import_reader(b"/two", &mut &b"hosted"[..], true)
            .unwrap();
        native.sync().unwrap();
        drop(native);
        let v = open(false).unwrap();
        assert_eq!(v.executable(b"/two").unwrap(), b"hosted");
    }
    // Reopen an NTFS-style private volume on all hosts. The ordinary data
    // file has physical bytes beyond logical EOF; only its prefix is visible.
    fn with_hidden_tail(dir: &Store) -> (u64, PathBuf, PathBuf) {
        let mut v = Vfs::open_disk(&dir.0, Default::default()).unwrap();
        let fd = v.open_at(AT_FDCWD, b"/held", 0x42, 0o700).unwrap();
        v.write(fd, b"prefix").unwrap();
        let inode = u64::from_le_bytes(v.stat_fd(fd).unwrap()[8..16].try_into().unwrap());
        v.close(fd).unwrap();
        v.sync().unwrap();
        drop(v);
        let name = Key::Data(inode).object_name().unwrap();
        let data = dir.0.join("objects").join(&name);
        let records = dir.0.join("reservations-v1");
        fs::create_dir(&records).unwrap();
        let marker = records.join(&name);
        let mut bytes = b"TRMEOF01".to_vec();
        bytes.extend(6u64.to_le_bytes());
        bytes.extend((!6u64).to_le_bytes());
        fs::write(&marker, bytes).unwrap();
        let f = OpenOptions::new().write(true).open(&data).unwrap();
        f.set_len(1 << 20).unwrap();
        (inode, data, marker)
    }

    #[test]
    fn reserved_tail_reopens_over_device_then_hosted_and_refunds_quota_on_shrink() {
        let dir = Store::new();
        let (inode, data, marker) = with_hidden_tail(&dir);
        fs::write(marker.with_extension("new"), b"interrupted").unwrap();
        let r = remote(&dir, false).unwrap();
        assert!(!marker.with_extension("new").exists());
        let mut bytes = Vec::new();
        r.read(Key::Data(inode))
            .unwrap()
            .read_to_end(&mut bytes)
            .unwrap();
        assert_eq!(bytes, b"prefix");
        let info = r.info(Key::Data(inode)).unwrap().unwrap();
        assert_eq!((info.length, info.reserved), (6, Some(1 << 20)));
        let mut v = Vfs::open_store(Box::new(r), Default::default()).unwrap();
        assert_eq!(v.allocated_bytes(), 1 << 20);
        v.set_storage_limits(StorageLimits {
            file_bytes: 1 << 20,
            ..StorageLimits::disk()
        })
        .unwrap();
        let fd = v.open_at(AT_FDCWD, b"/held", 2, 0).unwrap();
        assert_eq!(v.seek(fd, 0, 2), Ok(6));
        assert_eq!(v.pread(fd, 12, 0).unwrap(), b"prefix");
        assert_eq!(v.allocate_fd(fd, 1, 1 << 20, 1), Err(Errno(28)));
        v.pwrite(fd, b"end", 8192).unwrap();
        assert_eq!(v.seek(fd, 0, 2), Ok(8195));
        assert_eq!(v.allocated_bytes(), 1 << 20);
        v.close(fd).unwrap();
        v.sync().unwrap();
        drop(v);
        let mut v = Vfs::open_disk(&dir.0, Default::default()).unwrap();
        let fd = v.open_at(AT_FDCWD, b"/held", 2, 0).unwrap();
        assert_eq!(v.seek(fd, 0, 2), Ok(8195));
        assert_eq!(v.pread(fd, 8, 8190).unwrap(), b"\0\0end");
        v.truncate_fd(fd, 16384).unwrap();
        assert_eq!(fs::metadata(&data).unwrap().len(), 1 << 20);
        assert_eq!(v.pread(fd, 32, 16374).unwrap(), [0; 10]);
        v.truncate_fd(fd, 3).unwrap();
        assert_eq!(v.allocated_bytes(), 3);
        assert!(!marker.exists());
        assert_eq!(fs::metadata(&data).unwrap().len(), 3);
        v.sync().unwrap();
        drop(v);
        let v =
            Vfs::open_store(Box::new(remote(&dir, false).unwrap()), Default::default()).unwrap();
        assert_eq!(v.executable(b"/held").unwrap(), b"pre");
    }

    #[test]
    fn reserved_tail_rejects_corrupt_metadata_and_survives_interrupted_truncate() {
        let dir = Store::new();
        let (_, data, marker) = with_hidden_tail(&dir);
        let record = fs::read(&marker).unwrap();
        fs::write(&marker, &record[..20]).unwrap();
        assert!(matches!(remote(&dir, false), Err(Errno(22))));
        let mut bad = record.clone();
        bad[8] ^= 8;
        fs::write(&marker, bad).unwrap();
        assert!(matches!(
            Vfs::open_disk(&dir.0, Default::default()),
            Err(Errno(22))
        ));
        fs::write(&marker, record).unwrap();
        OpenOptions::new()
            .write(true)
            .open(&data)
            .unwrap()
            .set_len(2)
            .unwrap();
        let mut v = Vfs::open_disk(&dir.0, Default::default()).unwrap();
        let fd = v.open_at(AT_FDCWD, b"/held", 2, 0).unwrap();
        assert_eq!(v.pread(fd, 8, 0).unwrap(), b"pr");
        v.pwrite(fd, b"!", 2).unwrap();
        v.sync().unwrap();
        drop(v);
        assert!(!marker.exists());
        let v = Vfs::open_disk(&dir.0, Default::default()).unwrap();
        assert_eq!(v.executable(b"/held").unwrap(), b"pr!");
    }

    #[test]
    fn reserved_tail_ends_on_full_growth_and_does_not_survive_inode_reuse() {
        let dir = Store::new();
        let (inode, _, marker) = with_hidden_tail(&dir);
        let r = remote(&dir, false).unwrap();
        let file = r.open_object(inode, true).unwrap();
        file.write_at(b"!", (1 << 20) - 1).unwrap();
        assert!(!marker.exists());
        assert_eq!(r.info(Key::Data(inode)).unwrap().unwrap().length, 1 << 20);
        drop(file);
        drop(r);
        let dir = Store::new();
        let (inode, _, marker) = with_hidden_tail(&dir);
        let r = remote(&dir, false).unwrap();
        r.remove(Key::Data(inode)).unwrap();
        assert!(!marker.exists());
        let next = r.create_object(inode).unwrap();
        next.write_at(b"new", 0).unwrap();
        let info = r.info(Key::Data(inode)).unwrap().unwrap();
        assert_eq!((info.length, info.reserved), (3, None));
    }

    #[test]
    fn reserved_tail_snapshot_roundtrip_and_reset_after_incomplete_record() {
        let dir = Store::new();
        let (_, _, marker) = with_hidden_tail(&dir);
        let copy = Store::new();
        fs::create_dir_all(&copy.0).unwrap();
        for item in fs::read_dir(&dir.0).unwrap() {
            let entry = item.unwrap();
            let target = copy.0.join(entry.file_name());
            if entry.file_type().unwrap().is_dir() {
                fs::create_dir(&target).unwrap();
                for object in fs::read_dir(entry.path()).unwrap() {
                    let object = object.unwrap();
                    fs::copy(object.path(), target.join(object.file_name())).unwrap();
                }
            } else {
                fs::copy(entry.path(), target).unwrap();
            }
        }
        fs::write(&marker, b"short").unwrap();
        assert!(matches!(remote(&dir, false), Err(Errno(22))));
        Vfs::reset_disk(&dir.0).unwrap();
        let mut v =
            Vfs::open_store(Box::new(remote(&copy, false).unwrap()), Default::default()).unwrap();
        assert_eq!(v.executable(b"/held").unwrap(), b"prefix");
        let fd = v.open_at(AT_FDCWD, b"/held", 2, 0).unwrap();
        v.truncate_fd(fd, 6).unwrap();
        v.sync().unwrap();
        drop(v);
        assert!(!copy.0.join("reservations-v1").exists());
        let v = Vfs::open_disk(&copy.0, Default::default()).unwrap();
        assert_eq!(v.executable(b"/held").unwrap(), b"prefix");
    }
}
