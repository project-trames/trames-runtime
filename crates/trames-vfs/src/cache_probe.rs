// SPDX-License-Identifier: GPL-3.0-or-later
//! Freestanding link test. Run against the same cache and device request
//! types as the rest of the VFS, including reads detached by a byte writer.
use crate::{file_cache::Cache, Errno};
use alloc::{sync::Arc, vec, vec::Vec};
use trames_memory::{
    CgroupMemoryKind, CgroupMemoryTarget, CgroupPageCharge, CgroupReclaim, MemoryCgroup, PAGE_SIZE,
};
const SIZE: usize = PAGE_SIZE as usize;

pub fn check_file_cache() {
    let group = MemoryCgroup::new(None);
    let task = Arc::new(CgroupMemoryTarget::default());
    task.set(Some(group.clone()));
    let _task = task.scope();
    let cache = Arc::new(Cache::default());
    // A short backend read must fill the remainder of its first page. A
    // following full window can then retain the partial last page.
    let mut window = crate::file_cache::ReadWindow::default();
    let length = 2 * PAGE_SIZE + 3;
    let mut reads = 0;
    let first = window
        .page(&cache, 0, length, length, |offset, count| {
            reads += 1;
            if reads == 1 {
                assert_eq!((offset, count), (0, length as usize));
                Ok(vec![1; 7])
            } else {
                assert_eq!((offset, count), (7, SIZE - 7));
                Ok(vec![2; count])
            }
        })
        .unwrap();
    assert_eq!((reads, first.len(), first[6], first[7]), (2, SIZE, 1, 2));
    let second = window
        .page(&cache, PAGE_SIZE, length, length, |offset, count| {
            assert_eq!((offset, count), (PAGE_SIZE, SIZE + 3));
            Ok(vec![3; count])
        })
        .unwrap();
    assert_eq!(second.len(), SIZE);
    let last = window
        .page(&cache, 2 * PAGE_SIZE, length, length, |_, _| {
            panic!("re-read bytes from the same read window")
        })
        .unwrap();
    assert_eq!(last, [3; 3]);
    assert!(cache.load(0, || Err(Errno(5))).is_err());
    assert_eq!(group.current(), 0);
    let page = cache.load(0, || Ok(vec![7; 3])).unwrap();
    assert!(cache.resident(1));
    cache.extended(3, 8);
    cache.written_from(7, &[9], None);
    let mut data = Vec::new();
    cache.read_resident_into(0, 8, &mut data).unwrap().unwrap();
    assert_eq!(data, [7, 7, 7, 0, 0, 0, 0, 9]);
    cache.truncated(2);
    assert_eq!(cache.reclaim(&group, SIZE), 0);
    drop(page);
    assert_eq!(cache.reclaim(&group, SIZE), SIZE);
    assert_eq!(group.current(), 0);
    let cell = cache.page(PAGE_SIZE);
    let charge = CgroupPageCharge::new(CgroupMemoryKind::File).unwrap();
    cell.adopt(&charge);
    let mapped = cell.load(None, || Ok(vec![11; 4])).unwrap();
    cell.zero_tail(1);
    assert_eq!(cell.contents().unwrap().valid, 1);
    let mut published = false;
    assert!(
        cache.discard_mapped(PAGE_SIZE, &cell.owners, &mapped.bytes, || {
            published = true;
        })
    );
    assert!(published);
    assert!(
        !cache.discard_mapped(PAGE_SIZE, &cell.owners, &mapped.bytes, || {
            panic!("eviction published twice")
        })
    );
    assert_eq!(group.current(), SIZE);
    drop(charge);
    drop(mapped);
    assert_eq!(group.current(), 0);
    cache.truncated(0);
}
