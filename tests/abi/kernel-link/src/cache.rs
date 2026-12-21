// SPDX-License-Identifier: GPL-3.0-or-later
//! Exercise real cache, shmem and resource-wait code in the resident image.
use super::{file_cache::Cache, resource_io, shared_account, Errno};
use alloc::{sync::Arc, vec, vec::Vec};
use core::sync::atomic::Ordering::Relaxed;
use trames_memory::{
    CgroupMemoryKind, CgroupMemoryTarget, CgroupPageCharge, CgroupReclaim, MemoryCgroup,
    MemoryError, PAGE_SIZE,
};
const SIZE: usize = PAGE_SIZE as usize;

// Observe invalidation without needing the whole VFS namespace in this probe.
pub(crate) mod mapped {
    use core::{
        ops::Range,
        sync::atomic::{AtomicUsize, Ordering::Relaxed},
    };
    #[derive(Default)]
    pub struct MappingState(pub AtomicUsize);
    impl MappingState {
        pub fn replaced(&self, bytes: Range<u64>) {
            assert_eq!(bytes, super::PAGE_SIZE..2 * super::PAGE_SIZE);
            assert!(!crate::PREEMPT.disabled());
            self.0.fetch_add(1, Relaxed);
        }
    }
}

pub fn file() {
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
    cache.written(7, &[9]);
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

pub fn shmem() {
    let group = MemoryCgroup::new(None);
    let task = Arc::new(CgroupMemoryTarget::default());
    task.set(Some(group.clone()));
    let _task = task.scope();
    let file = trames_memory::anonymous_file(Default::default()).unwrap();
    shared_account::install(&file, false).unwrap();
    file.set_len(4 * SIZE).unwrap();
    let cell = shared_account::cell(&file, PAGE_SIZE).unwrap();
    let observer = Arc::new(mapped::MappingState::default());
    cell.observe(&observer);
    cell.observe(&observer);
    assert_eq!(group.current(), 0);
    file.reserve_range(SIZE, 2 * SIZE).unwrap();
    assert_eq!(group.current(), 2 * SIZE);
    assert!(shared_account::has_allocated_after(&file, PAGE_SIZE));
    let first = cell.load(&file, PAGE_SIZE).unwrap();
    let second = cell.load(&file, PAGE_SIZE).unwrap();
    assert!(Arc::ptr_eq(&first, &second));
    assert_eq!(group.current(), 2 * SIZE);
    cell.dirty.store(true, Relaxed);
    file.set_len(SIZE).unwrap();
    assert!(!cell.dirty.load(Relaxed));
    assert_eq!(observer.0.load(Relaxed), 1);
    assert!(!shared_account::has_allocated_after(&file, PAGE_SIZE));
    assert_eq!(group.current(), SIZE);
    drop(first);
    drop(second);
    assert_eq!(group.current(), 0);

    // A second actor cannot register a cell inside the current allocation.
    // Wait and resume outside the provider admission without leaking a loan.
    let scope = resource_io::Scope::enter();
    file.with_accounting::<shared_account::Account, _>(|_| {
        assert!(matches!(shared_account::cell(&file, 0), Err(Errno(11))));
        assert!(resource_io::waiting());
    })
    .unwrap()
    .unwrap();
    let pending = scope.finish().unwrap();
    assert_eq!(pending.progress, 0);
    assert!(pending.wait.ready());
    let held = resource_io::holding(pending.wait.clone(), cell);
    assert!(held.ready());
    assert!(matches!(
        resource_io::memory_result(Some(pending), Ok(())),
        Err(MemoryError::Pending(_))
    ));
    assert!(shared_account::cell(&file, 0).is_ok());
    assert_eq!(resource_io::write_result(file.write_at(0, b"x")), Ok(1));
    let gate = Arc::new(crate::operation::Gate::default());
    drop(gate.for_caller().unwrap());
}
