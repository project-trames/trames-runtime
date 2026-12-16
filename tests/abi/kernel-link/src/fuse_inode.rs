// SPDX-License-Identifier: GPL-3.0-or-later
//! Run the actual FUSE access and permission state under the bare allocator.
use super::{Errno, Result};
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

pub(super) fn probe() {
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
