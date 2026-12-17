// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
const SHARED: u64 = 1 << 20;
const PRIVATE: u64 = 1 << 18;
const SLAVE: u64 = 1 << 19;
fn setup() -> Vfs {
    let mut v = Vfs::default();
    for path in [b"/src".as_slice(), b"/peer", b"/slave", b"/private"] {
        v.mkdir_at(AT_FDCWD, path, 0o755).unwrap();
    }
    v.mount(None, b"/src", Some(b"tmpfs"), 0, None).unwrap();
    v.mount(None, b"/src", None, SHARED, None).unwrap();
    for path in [b"/peer".as_slice(), b"/slave", b"/private"] {
        v.mount(Some(b"/src"), path, None, 4096, None).unwrap();
    }
    v.mount(None, b"/slave", None, SLAVE, None).unwrap();
    v.mount(None, b"/private", None, PRIVATE, None).unwrap();
    v
}
fn device(v: &Vfs, p: &[u8]) -> u64 {
    u64::from_le_bytes(v.stat_at(AT_FDCWD, p).unwrap()[..8].try_into().unwrap())
}
fn write(v: &mut Vfs, p: &[u8], bytes: &[u8]) {
    let fd = v.open_at(AT_FDCWD, p, 0x41, 0o644).unwrap();
    v.write(fd, bytes).unwrap();
    v.close(fd).unwrap();
}
fn read(v: &mut Vfs, p: &[u8]) -> Result<Vec<u8>> {
    let fd = v.open_at(AT_FDCWD, p, 0, 0)?;
    let value = v.read(fd, 1024);
    v.close(fd)?;
    value
}
#[test]
fn shared_peer_slave_and_private_mounts_have_real_one_way_visibility() {
    let mut v = setup();
    v.mkdir_at(AT_FDCWD, b"/src/sub", 0o755).unwrap();
    let underlying = device(&v, b"/private/sub");
    v.mount(None, b"/src/sub", Some(b"tmpfs"), 0, None).unwrap();
    let actual = device(&v, b"/src/sub");
    assert_ne!(actual, underlying);
    assert_eq!(device(&v, b"/peer/sub"), actual);
    assert_eq!(device(&v, b"/slave/sub"), actual);
    assert_eq!(device(&v, b"/private/sub"), underlying);
    let busy = v.open_at(AT_FDCWD, b"/peer/sub", O_DIRECTORY, 0).unwrap();
    assert_eq!(v.umount(b"/src/sub", 0), Err(Errno(16)));
    assert_eq!(device(&v, b"/src/sub"), actual);
    assert_eq!(device(&v, b"/slave/sub"), actual);
    v.close(busy).unwrap();
    write(&mut v, b"/src/sub/value", b"original");
    assert_eq!(read(&mut v, b"/slave/sub/value").unwrap(), b"original");
    assert_eq!(read(&mut v, b"/private/sub/value"), Err(Errno(2)));
    v.umount(b"/slave/sub", 0).unwrap();
    assert_eq!(device(&v, b"/slave/sub"), underlying);
    assert_eq!(device(&v, b"/src/sub"), actual);
    v.umount(b"/src/sub", 0).unwrap();
    assert_eq!(device(&v, b"/peer/sub"), underlying);
    v.mkdir_at(AT_FDCWD, b"/slave/local", 0o755).unwrap();
    v.mount(None, b"/slave/local", Some(b"tmpfs"), 0, None)
        .unwrap();
    assert_ne!(device(&v, b"/slave/local"), device(&v, b"/src/local"));
}
#[test]
fn namespace_clone_preserves_peers_then_recursive_private_detaches_them() {
    let mut parent = setup();
    parent.mkdir_at(AT_FDCWD, b"/src/sub", 0o755).unwrap();
    let mut child = parent.clone();
    child.unshare_mounts().unwrap();
    assert!(Arc::ptr_eq(
        &parent.mount_admin().unwrap(),
        &child.mount_admin().unwrap()
    ));
    let observer = parent.path_queries();
    child
        .mount(None, b"/src/sub", Some(b"tmpfs"), 0, None)
        .unwrap();
    assert_eq!(device(&parent, b"/src/sub"), device(&child, b"/peer/sub"));
    assert_eq!(
        device(&observer.view.borrow(), b"/src/sub"),
        device(&child, b"/src/sub")
    );
    parent
        .mount(None, b"/", None, PRIVATE | 16384, None)
        .unwrap();
    let old = device(&parent, b"/src/sub");
    child.umount(b"/src/sub", 0).unwrap();
    assert_eq!(device(&parent, b"/src/sub"), old);
    assert_ne!(device(&child, b"/src/sub"), old);
    let mut independent = parent.clone();
    independent.unshare_mounts().unwrap();
    assert!(!Arc::ptr_eq(
        &parent.mount_admin().unwrap(),
        &independent.mount_admin().unwrap()
    ));
}
#[test]
fn shared_slave_group_relays_events_downstream_but_not_back_up() {
    let mut parent = setup();
    parent.mount(None, b"/slave", None, SHARED, None).unwrap();
    let mut child = parent.clone();
    child.unshare_mounts().unwrap();
    parent.mkdir_at(AT_FDCWD, b"/src/down", 0o755).unwrap();
    parent
        .mount(None, b"/src/down", Some(b"tmpfs"), 0, None)
        .unwrap();
    assert_eq!(
        device(&parent, b"/src/down"),
        device(&child, b"/slave/down")
    );
    child.mkdir_at(AT_FDCWD, b"/slave/local", 0o755).unwrap();
    child
        .mount(None, b"/slave/local", Some(b"tmpfs"), 0, None)
        .unwrap();
    assert_eq!(
        device(&child, b"/slave/local"),
        device(&parent, b"/slave/local")
    );
    assert_ne!(
        device(&parent, b"/src/local"),
        device(&parent, b"/slave/local")
    );
    child.umount(b"/slave/down", 0).unwrap();
    assert_ne!(
        device(&parent, b"/slave/down"),
        device(&parent, b"/src/down")
    );
}
#[test]
fn propagation_metadata_does_not_retain_dead_namespaces() {
    let v = setup();
    let mut child = v.clone();
    child.unshare_mounts().unwrap();
    let weak = Arc::downgrade(&child.mounts.as_ref().unwrap().0);
    drop(child);
    assert!(weak.upgrade().is_none());
    let mut next = v.clone();
    next.unshare_mounts().unwrap();
    assert_eq!(next.mount_admin().unwrap().namespaces().len(), 2);
}
#[test]
fn downstream_slave_reparents_when_its_last_immediate_master_disappears() {
    let mut v = setup();
    v.mkdir_at(AT_FDCWD, b"/downstream", 0o755).unwrap();
    v.mount(None, b"/slave", None, SHARED, None).unwrap();
    v.mount(Some(b"/slave"), b"/downstream", None, 4096, None)
        .unwrap();
    v.mount(None, b"/downstream", None, SLAVE, None).unwrap();
    v.umount(b"/slave", 0).unwrap();
    v.mkdir_at(AT_FDCWD, b"/src/after", 0o755).unwrap();
    v.mount(None, b"/src/after", Some(b"tmpfs"), 0, None)
        .unwrap();
    assert_eq!(device(&v, b"/src/after"), device(&v, b"/downstream/after"));
}
#[test]
fn tmpfs_owners_are_guest_ids_and_invalid_ids_do_not_publish_a_mount() {
    let mut v = setup();
    let before = v.mounts.as_ref().unwrap().0.borrow().mounts.len();
    for options in [b"uid=-1".as_slice(), b"gid=4294967295", b"uid=4294967296"] {
        assert_eq!(
            v.mount(None, b"/private", Some(b"tmpfs"), 0, Some(options)),
            Err(Errno(22))
        );
    }
    assert_eq!(v.mounts.as_ref().unwrap().0.borrow().mounts.len(), before);
    v.mount(
        None,
        b"/private",
        Some(b"tmpfs"),
        14,
        Some(b"mode=750,uid=1000,gid=1007"),
    )
    .unwrap();
    let s = v.stat_at(AT_FDCWD, b"/private").unwrap();
    assert_eq!(u32::from_le_bytes(s[24..28].try_into().unwrap()), 1000);
    assert_eq!(u32::from_le_bytes(s[28..32].try_into().unwrap()), 1007);
    assert_eq!(
        u32::from_le_bytes(s[16..20].try_into().unwrap()) & 0o7777,
        0o750
    );
}

#[test]
fn move_into_shared_parent_preserves_tree_and_propagates_nested_events() {
    let mut v = setup();
    v.mkdir_at(AT_FDCWD, b"/src/dest", 0o755).unwrap();
    let mut other = v.clone();
    other.unshare_mounts().unwrap();
    v.mkdir_at(AT_FDCWD, b"/stage", 0o755).unwrap();
    v.mount(None, b"/stage", Some(b"tmpfs"), 0, None).unwrap();
    v.mkdir_at(AT_FDCWD, b"/stage/nest", 0o755).unwrap();
    v.mount(None, b"/stage/nest", Some(b"tmpfs"), 0, None)
        .unwrap();
    let id = v.mount_id_at(AT_FDCWD, b"/stage/nest", false).unwrap();
    write(&mut v, b"/stage/nest/marker", b"shared");
    let count = v.mounts.as_ref().unwrap().0.borrow().mounts.len();
    v.mount(Some(b"/stage"), b"/src/dest", None, 8192, None)
        .unwrap();
    assert_eq!(v.mount_id_at(AT_FDCWD, b"/src/dest/nest", false), Ok(id));
    assert_eq!(
        v.mounts.as_ref().unwrap().0.borrow().mounts.len(),
        count + 4
    );
    assert_eq!(
        read(&mut other, b"/slave/dest/nest/marker").unwrap(),
        b"shared"
    );
    assert_eq!(read(&mut v, b"/private/dest/nest/marker"), Err(Errno(2)));
    v.mkdir_at(AT_FDCWD, b"/src/dest/nest/late", 0o755).unwrap();
    other
        .mount(None, b"/peer/dest/nest/late", Some(b"tmpfs"), 0, None)
        .unwrap();
    let late = device(&other, b"/peer/dest/nest/late");
    assert_eq!(device(&v, b"/src/dest/nest/late"), late);
    assert_eq!(device(&v, b"/slave/dest/nest/late"), late);
    assert_eq!(
        v.mount(Some(b"/src/dest"), b"/stage", None, 8192, None),
        Err(Errno(22))
    );
    v.umount(b"/src/dest", 2).unwrap();
    assert_eq!(read(&mut other, b"/peer/dest/nest/marker"), Err(Errno(2)));
}

#[test]
fn move_rejects_unbindable_and_exhausted_recipients_before_reparenting() {
    let mut v = setup();
    v.mkdir_at(AT_FDCWD, b"/src/dest", 0o755).unwrap();
    v.mkdir_at(AT_FDCWD, b"/stage", 0o755).unwrap();
    v.mount(None, b"/stage", Some(b"tmpfs"), 0, None).unwrap();
    let original = device(&v, b"/stage");
    v.mount(None, b"/stage", None, 1 << 17, None).unwrap();
    assert_eq!(
        v.mount(Some(b"/stage"), b"/src/dest", None, 8192, None),
        Err(Errno(22))
    );
    v.mount(None, b"/stage", None, PRIVATE, None).unwrap();
    let count = v.mounts.as_ref().unwrap().0.borrow().mounts.len();
    v.pseudo.borrow().mount_policy.set((count + 1) as u32);
    assert_eq!(
        v.mount(Some(b"/stage"), b"/src/dest", None, 8192, None),
        Err(Errno(28))
    );
    assert_eq!(device(&v, b"/stage"), original);
    for p in [b"/peer/dest".as_slice(), b"/src/dest", b"/slave/dest"] {
        assert_eq!(device(&v, p), device(&v, b"/src"));
    }
    v.mount(Some(b"/stage"), b"/slave/dest", None, 8192, None)
        .unwrap();
    assert_eq!(device(&v, b"/slave/dest"), original);
    assert_ne!(device(&v, b"/src/dest"), original);
    v.mount(Some(b"/slave/dest"), b"/stage", None, 8192, None)
        .unwrap();
    assert_eq!(device(&v, b"/stage"), original);
}

#[test]
fn recursive_root_bind_follows_boot_mounts_after_namespace_clone() {
    let mut v = Vfs::default();
    for dir in [b"/run".as_slice(), b"/proc", b"/sys"] {
        v.mkdir_at(AT_FDCWD, dir, 0o755).unwrap();
    }
    v.set_runtime_info(
        1,
        RuntimeInfo {
            processes: vec![ProcessInfo {
                pid: 1,
                tgid: 1,
                ..Default::default()
            }],
            ..Default::default()
        },
    );
    v.mount(None, b"/run", Some(b"tmpfs"), 0, None).unwrap();
    v.mount(None, b"/", None, SHARED | 16384, None).unwrap();
    v.unshare_mounts().unwrap();
    v.mount(None, b"/", None, SLAVE | 16384, None).unwrap();
    v.mkdir_at(AT_FDCWD, b"/run/stage", 0o755).unwrap();
    v.mkdir_at(AT_FDCWD, b"/run/alt", 0o755).unwrap();
    v.mount(Some(b"/"), b"/run/stage", None, 4096 | 16384, None)
        .unwrap();
    v.mount(Some(b"proc"), b"/run/alt", Some(b"proc"), 14, None)
        .unwrap();
    for (path, kind) in [
        (b"/run/stage/proc".as_slice(), Kind::Proc),
        (b"/run/stage/sys", Kind::Sysfs),
    ] {
        let walk = v
            .start_path_walk(AT_FDCWD, path, true, true, 0, true, None)
            .unwrap();
        let (target, _) = v
            .resolve_walk(
                walk,
                Some(ResolveOperation::ResumeFuse(
                    fuse::PathOperation::ResolveEntry,
                    true,
                )),
            )
            .unwrap();
        let ordinary = v.mount_location(path, true).unwrap().mount.unwrap();
        assert_eq!(ordinary.kind, kind);
        assert!(Arc::ptr_eq(&ordinary, &target.mount.unwrap()));
    }
    v.umount(b"/run/stage/proc", 2).unwrap();
    v.mount(Some(b"/run/alt"), b"/run/stage/proc", None, 8192, None)
        .unwrap();
    for leaf in [
        b"/run/stage/proc/sys/kernel/domainname".as_slice(),
        b"/run/stage/proc/sys/kernel/hostname",
    ] {
        v.mount(Some(leaf), leaf, None, 4096 | 16384, None).unwrap();
        let file = v.mount_location(leaf, true).unwrap().mount.unwrap();
        assert_eq!(file.kind, Kind::Proc);
        assert_eq!(
            file.reported_root(file.root_path(), b"/"),
            leaf.strip_prefix(b"/run/stage/proc".as_slice()).unwrap()
        );
        v.umount(leaf, 2).unwrap();
    }
}

#[test]
fn move_from_slave_to_corresponding_master_keeps_original_at_destination() {
    let mut v = setup();
    v.mkdir_at(AT_FDCWD, b"/slave/vol", 0o755).unwrap();
    v.mount(None, b"/slave/vol", Some(b"tmpfs"), 0, None)
        .unwrap();
    let original = v.mount_id_at(AT_FDCWD, b"/slave/vol", false).unwrap();
    let fd = v
        .open_at(AT_FDCWD, b"/slave/vol", O_PATH | O_DIRECTORY, 0)
        .unwrap();
    MountFdCall::Move {
        from: fd as i32,
        source: Vec::new(),
        to: AT_FDCWD,
        target: b"/src/vol".to_vec(),
        flags: 4,
    }
    .run(&mut v)
    .unwrap();
    assert_eq!(v.mount_id_at(AT_FDCWD, b"/src/vol", false), Ok(original));
    assert_ne!(v.mount_id_at(AT_FDCWD, b"/slave/vol", false), Ok(original));
    assert_eq!(device(&v, b"/slave/vol"), device(&v, b"/src/vol"));
    v.close(fd).unwrap();
    v.umount(b"/src/vol", 0).unwrap();
    assert_eq!(device(&v, b"/slave/vol"), device(&v, b"/slave"));
}
