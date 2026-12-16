// SPDX-License-Identifier: GPL-3.0-or-later
//! Run the actual FUSE access and permission state under the bare allocator.
use super::{Errno, Result, PREEMPT};
use core::{
    cell::Cell,
    sync::atomic::{AtomicBool, Ordering},
};
use trames_shared::state::Catalog;
#[path = "../../../../crates/trames-vfs/src/fuse/mount/identity.rs"]
mod identity;
use alloc::{sync::Arc, vec};
#[path = "../../../../crates/trames-vfs/src/fuse/mount/acl_cache.rs"]
mod acl_cache;
#[path = "../../../../crates/trames-vfs/src/fuse/mount/inode_access.rs"]
mod inode_access;
use acl_cache::{Cache, Claim, Kind, Read};

fn begin(cache: &Cache, kind: Kind) -> Claim {
    let Read::Pending(claim) = cache.begin(kind) else {
        panic!()
    };
    claim
}

#[derive(Default)]
struct Node(AtomicBool);
impl identity::Identity for Node {
    fn invalidate(self: &Arc<Self>) {
        assert!(PREEMPT.disabled());
        assert!(!self.0.swap(true, Ordering::Relaxed));
    }
}
fn identities() {
    let index = identity::Index::default();
    let key = (u64::MAX, 41);
    let file = Arc::new(Node::default());
    let other = Arc::new(Node::default());
    assert!(index.reconcile(key, 0o100000, Some(&file)).is_none());
    assert!(Arc::ptr_eq(
        &index.reconcile(key, 0o100000, Some(&other)).unwrap(),
        &file
    ));
    assert!(Arc::ptr_eq(&index.known(key, None).unwrap(), &file));
    assert!(index.reconcile(key, 0o040000, Some(&other)).is_none());
    assert!(file.0.load(Ordering::Relaxed));
    assert!(!other.0.load(Ordering::Relaxed));
    drop(file);
    index.release(key);
    assert!(Arc::ptr_eq(&index.current(key.0).unwrap(), &other));
    assert_eq!(index.live().len(), 1);
    assert!(index.reconcile((key.0, 42), 0o040000, None).is_none());
    assert!(other.0.load(Ordering::Relaxed));
    assert!(index.current(key.0).is_none());

    // Force a failed preparation. Only the winning displaced value reaches
    // the commit hook.
    let table = Catalog::<u64>::new(1);
    let raced = Cell::new(false);
    let commits = Cell::new(0);
    let old = table.edit_with_commit(
        |n| {
            assert!(!PREEMPT.disabled());
            if !raced.replace(true) {
                table.edit(|v| *v = 2);
            }
            core::mem::replace(n, 3)
        },
        |new, retired| {
            assert!(PREEMPT.disabled());
            assert_eq!((*new, *retired), (3, 2));
            commits.set(commits.get() + 1);
        },
    );
    assert_eq!((old, commits.get()), (2, 1));
}
pub(super) fn probe() {
    identities();
    let access = inode_access::Admission::default();
    assert!(access.try_read() && access.try_read());
    access.register();
    access.register();
    assert!(!access.read_ready() && !access.try_read() && !access.try_write());
    assert!(!access.unregister());
    assert!(!access.release_read());
    assert!(access.unregister());
    assert!(access.read_ready() && !access.write_ready());
    access.register();
    assert!(access.release_read() && access.write_ready());
    assert!(access.try_write() && access.writing());
    assert!(!access.unregister() && !access.try_read());
    access.release_write();
    assert!(access.read_ready());

    let cache = Cache::default();
    let old = begin(&cache, Kind::Access);
    cache.invalidate();
    let new = begin(&cache, Kind::Access);
    let observer = begin(&cache, Kind::Access);
    cache.complete(old, &Ok(None));
    cache.complete(observer, &Ok(None));
    assert!(cache.get(Kind::Access).is_none());
    cache.complete(new, &Ok(Some(Arc::new(vec![1, 2, 3]))));
    let Read::Cached(Some(bytes)) = cache.begin(Kind::Access) else {
        panic!()
    };
    assert_eq!(&bytes[..], &[1, 2, 3]);
    drop(bytes);
    cache.cancel(begin(&cache, Kind::Default));
    cache.complete(begin(&cache, Kind::Default), &Ok(None));
    assert_eq!(cache.get(Kind::Default), Some(None));
    cache.invalidate();
    assert_eq!(cache.get(Kind::Default), None);
    let root = Cache::uncached();
    root.complete(begin(&root, Kind::Access), &Ok(None));
    assert_eq!(root.get(Kind::Access), None);
}
