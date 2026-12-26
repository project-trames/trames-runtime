// SPDX-License-Identifier: GPL-3.0-or-later
//! Exercise real cache, shmem and resource-wait code in the resident image.
use super::{resource_io, shared_account, Errno};
use alloc::sync::Arc;
use core::sync::atomic::Ordering::Relaxed;
use trames_memory::{CgroupMemoryTarget, MemoryCgroup, MemoryError, PAGE_SIZE};
const SIZE: usize = PAGE_SIZE as usize;

// Observe invalidation without needing the whole VFS namespace in this probe.
pub(crate) mod mapped {
    use core::{
        ops::Range,
        sync::atomic::{AtomicUsize, Ordering::Relaxed},
    };
    pub struct Offset;
    impl Offset {
        pub fn retire_shared(&self) {
            panic!("unpublished offset retired");
        }
    }
    #[derive(Default)]
    pub struct MappingState(pub AtomicUsize);
    impl MappingState {
        pub fn replaced(&self, bytes: Range<u64>) {
            // Account observers cover the remaining shmem window.
            assert_eq!(bytes, super::PAGE_SIZE..trames_memory::shmem::WINDOW);
            assert!(!crate::PREEMPT.disabled());
            self.0.fetch_add(1, Relaxed);
        }
    }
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
    let account = file.accounting::<shared_account::Account>().unwrap();
    account.observe(&observer);
    account.observe(&observer);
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
    assert!(!resource_io::can_suspend());
    let scope = resource_io::Scope::enter();
    assert!(resource_io::can_suspend());
    file.with_accounting::<shared_account::Account, _>(|_| {
        assert!(matches!(shared_account::cell(&file, 0), Err(Errno(11))));
        assert!(resource_io::waiting());
        assert!(!resource_io::can_suspend());
    })
    .unwrap()
    .unwrap();
    let pending = scope.finish().unwrap();
    assert_eq!(pending.progress, 0);
    assert!(pending.wait.ready());
    let held = resource_io::holding(pending.wait.clone(), Arc::new(cell));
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
