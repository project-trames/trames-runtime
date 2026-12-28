// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use crate::{CpuMemory, MappedResidents, Memory, PageBacking, Permissions, SharedPage};

const BASE: u64 = 0x40000;
struct CachePage {
    owners: MappedResidents,
    bytes: Arc<SharedPage>,
    identity: u64,
    group: Option<Arc<MemoryCgroup>>,
}
impl CachePage {
    fn new() -> Arc<Self> {
        Self::owned_by(None)
    }
    fn owned_by(group: Option<Arc<MemoryCgroup>>) -> Arc<Self> {
        Arc::new(Self {
            group,
            owners: Default::default(),
            bytes: Arc::new(SharedPage::new([9; PAGE_SIZE as usize])),
            identity: crate::new_backing_identity(),
        })
    }
}
impl PageBacking for CachePage {
    fn reclaimed(&self, group: &MemoryCgroup) -> bool {
        // Simulate a provider retaining the last eviction's owner across
        // a refault. Only the invalidated charges should be retired.
        self.group
            .as_ref()
            .is_none_or(|owner| owner.is_within(group))
    }
    fn mapped_residents(&self) -> Option<&MappedResidents> {
        Some(&self.owners)
    }
    fn parallel_key(&self) -> Option<(u64, u64)> {
        Some((self.identity, 0))
    }
    fn shared_page(&self) -> Option<Arc<SharedPage>> {
        Some(self.bytes.clone())
    }
    fn cpu_borrow_safe(&self) -> bool {
        true
    }
    fn check(&self, _: u64) -> Result<(), MemoryError> {
        Ok(())
    }
    fn read(&self, offset: usize, out: &mut [u8]) -> Result<(), MemoryError> {
        self.bytes.copy_read(offset, out);
        Ok(())
    }
    fn write(&self, offset: usize, bytes: &[u8]) -> Result<(), MemoryError> {
        self.bytes.copy_write(offset, bytes);
        Ok(())
    }
    fn sync(&self) -> Result<(), MemoryError> {
        Ok(())
    }
    fn version(&self) -> u64 {
        0
    }
    fn writable(&self) -> bool {
        true
    }
    fn next_page(&self, _: u64) -> Result<Arc<dyn PageBacking>, MemoryError> {
        Err(MemoryError::InvalidRange)
    }
}
fn mapped(page: &Arc<CachePage>, shared: bool) -> Memory {
    let mut memory = Memory::default();
    memory
        .map_backed(BASE, vec![page.clone()], shared, Permissions::RW, false)
        .unwrap();
    memory
}

#[test]
fn joined_eviction_releases_all_old_aliases_without_rebuilding_unrelated_frames() {
    use core::ops::Range;
    #[derive(Default)]
    struct Backend(trames_shared::state::Slot<Vec<Range<u64>>>);
    impl crate::ExecutionState for Backend {
        fn invalidate_instructions(&self) {}
        fn release_joined_mappings(&self, range: Range<u64>) {
            self.0.with(|all| all.push(range));
        }
    }
    let group = MemoryCgroup::new(None);
    let target = Arc::new(CgroupMemoryTarget::default());
    let _scope = target.scope();
    target.set(Some(group.clone()));
    let cache = CachePage::new();
    let other = CachePage::new();
    let mut memory = mapped(&cache, true);
    for (n, backing) in [(1, &cache), (2, &other), (3, &cache)] {
        memory
            .map_backed(
                BASE + n * PAGE_SIZE,
                vec![backing.clone()],
                true,
                Permissions::RW,
                false,
            )
            .unwrap();
    }
    memory.set_total_limit(1 << 28).unwrap();
    let pressure = memory.memory_pressure(None);
    let backend = Arc::new(Backend::default());
    memory
        .get_or_init_execution_state(|| Ok(backend.clone()))
        .unwrap();
    let mut registry = crate::parallel::Registry::default();
    registry.use_fastmem();
    let report = memory.memory_report();
    report.bind_read_waker(Arc::new(|_| {}));
    let view = memory.parallel_view(&mut registry).unwrap();
    for n in 0..4 {
        assert_eq!(view.read_array::<1>(BASE + n * PAGE_SIZE).unwrap(), [9]);
    }
    let wait = group.release_mappings(PAGE_SIZE as usize).unwrap();
    assert!(
        !memory.activate_proc_reads(),
        "retained view must block withdrawal"
    );
    drop(view);
    memory.publish_joined().unwrap();
    assert!(memory.activate_proc_reads() && wait.ready());
    assert!(backend.0.replace(Vec::new()).is_empty());
    assert_eq!(pressure.scanned_pages(), 0);
    let view = memory.parallel_view(&mut registry).unwrap();
    assert_eq!(
        registry.metrics.full_rebuilds, 1,
        "no-op kept the original snapshot"
    );
    drop(view);
    memory.publish_joined().unwrap();

    // Peers in this test binary can advance the process-wide backing
    // revision during the preceding no-op. Measure this eviction alone.
    let updates = registry.metrics.incremental_updates;
    assert!(cache.owners.mark_reclaimed());
    cache.owners.invalidate_evicted_cache();
    assert_eq!(memory.resident_bytes(), PAGE_SIZE as usize);
    let wait = group.release_mappings(PAGE_SIZE as usize).unwrap();
    assert!(memory.activate_proc_reads() && wait.ready());
    assert_eq!(pressure.scanned_pages(), 3);
    assert_eq!(
        backend.0.replace(Vec::new()),
        vec![
            BASE..BASE + 2 * PAGE_SIZE,
            BASE + 3 * PAGE_SIZE..BASE + 4 * PAGE_SIZE
        ]
    );
    let view = memory.parallel_view(&mut registry).unwrap();
    assert_eq!(registry.metrics.full_rebuilds, 1);
    assert_eq!(registry.metrics.incremental_updates - updates, 1);
    for n in 0..4 {
        assert_eq!(view.read_array::<1>(BASE + n * PAGE_SIZE).unwrap(), [9]);
    }
    drop(view);
    memory.publish_joined().unwrap();
    assert_eq!(memory.resident_bytes(), 4 * PAGE_SIZE as usize);
    assert!(group.release_mappings(8 * PAGE_SIZE as usize).is_none());
    assert!(!report.has_requested_reads());
    assert!(other.owners.mark_reclaimed());
    other.owners.invalidate_evicted_cache();
    let wait = group.release_mappings(PAGE_SIZE as usize).unwrap();
    assert!(memory.activate_proc_reads() && wait.ready());
    assert_eq!(
        backend.0.replace(Vec::new()),
        vec![BASE + 2 * PAGE_SIZE..BASE + 3 * PAGE_SIZE],
        "only the newer eviction can revoke a mapping"
    );
    assert_eq!(memory.resident_bytes(), 3 * PAGE_SIZE as usize);
    assert_eq!(pressure.scanned_pages(), 4);
}

#[test]
fn interpreter_reader_rechecks_live_residency_without_losing_shared_bytes() {
    let cache = CachePage::new();
    let mut memory = mapped(&cache, true);
    memory.set_limit(PAGE_SIZE as usize).unwrap();
    let mut view = memory.parallel_view(&mut Default::default()).unwrap();
    assert!(unsafe { view.interpreter_read(BASE) }.is_none());
    assert_eq!(view.read_array::<8>(BASE).unwrap(), [9; 8]);
    assert!(unsafe { view.interpreter_page(BASE, false) }.is_none());
    let reader = unsafe { view.interpreter_read(BASE) }.unwrap();
    let mut bytes = [0; 8];
    assert!(unsafe { reader.copy(0, &mut bytes) });
    assert_eq!(bytes, [9; 8]);
    cache.bytes.copy_write(0, &[13; 8]);
    assert!(unsafe { reader.copy(0, &mut bytes) });
    assert_eq!(bytes, [13; 8]);
    assert_eq!(
        unsafe { reader.with_read(4088, 8, |pointer| crate::raw::read_array::<8>(pointer)) },
        Some([9; 8])
    );
    cache.owners.invalidate_cache();
    assert_eq!(memory.resident_bytes(), 0);
    assert!(
        unsafe { reader.with_read::<()>(0, 8, |_| panic!("revoked reader invoked payload")) }
            .is_none()
    );
    bytes = [77; 8];
    assert!(!unsafe { reader.copy(0, &mut bytes) });
    assert_eq!(bytes, [77; 8], "revocation must not copy uncharged bytes");
    memory.set_limit(0).unwrap();
    assert!(matches!(
        view.read_array::<8>(BASE),
        Err(MemoryError::Limit)
    ));
    assert!(!unsafe { reader.copy(0, &mut bytes) });
    memory.set_limit(PAGE_SIZE as usize).unwrap();
    assert_eq!(view.read_array::<8>(BASE).unwrap(), [13; 8]);
    assert_eq!(memory.resident_bytes(), PAGE_SIZE as usize);
    assert!(unsafe { reader.copy(0, &mut bytes) });
    assert_eq!(bytes, [13; 8]);
}

#[test]
fn shared_aliases_and_fork_keep_one_first_owner_until_the_original_cache_page_dies() {
    let a = MemoryCgroup::new(None);
    let b = MemoryCgroup::new(None);
    a.set_limit(PAGE_SIZE as usize);
    b.set_limit(0);
    let target = Arc::new(CgroupMemoryTarget::default());
    let _scope = target.scope();
    target.set(Some(a.clone()));
    let cache = CachePage::new();
    let mut first = mapped(&cache, true);
    first
        .map_backed(
            BASE + PAGE_SIZE,
            vec![cache.clone()],
            true,
            Permissions::RW,
            false,
        )
        .unwrap();
    assert_eq!(first.read_array::<1>(BASE).unwrap(), [9]);
    assert_eq!(first.read_array::<1>(BASE + PAGE_SIZE).unwrap(), [9]);
    assert_eq!(first.resident_bytes(), 2 * PAGE_SIZE as usize);
    assert_eq!(a.current(), PAGE_SIZE as usize);
    let mut fork = first.clone();
    drop(first);
    assert_eq!(a.current(), PAGE_SIZE as usize);
    target.set(Some(b.clone()));
    let other = mapped(&cache, true);
    assert_eq!(other.read_array::<1>(BASE).unwrap(), [9]);
    assert_eq!(b.current(), 0, "an alias is not a new physical page");
    fork.write_array(BASE, [7]).unwrap();
    assert_eq!(other.read_array::<1>(BASE).unwrap(), [7]);
    drop((fork, other));
    assert_eq!(
        a.current(),
        PAGE_SIZE as usize,
        "cached physical storage still exists"
    );
    drop(cache);
    assert_eq!(a.current(), 0);
}

#[test]
fn private_first_write_charges_the_actual_writer_in_all_shared_memory_access_paths() {
    for mechanism in 0..3 {
        let a = MemoryCgroup::new(None);
        let b = MemoryCgroup::new(None);
        a.set_limit(PAGE_SIZE as usize);
        b.set_limit(PAGE_SIZE as usize);
        let target = Arc::new(CgroupMemoryTarget::default());
        let _scope = target.scope();
        target.set(Some(a.clone()));
        let cache = CachePage::new();
        let mut memory = mapped(&cache, false);
        assert_eq!(memory.read_array::<1>(BASE).unwrap(), [9]);
        assert!(
            !memory.hardware_page_info(BASE).unwrap().writable,
            "a read-paid private cache page must fault before hardware writes"
        );
        assert_eq!(a.current(), PAGE_SIZE as usize);
        target.set(Some(b.clone()));
        match mechanism {
            0 => memory.write_array(BASE, [3]).unwrap(),
            1 => {
                memory
                    .with_write_chunk(BASE, 1, |bytes| bytes[0] = 3)
                    .unwrap();
            }
            _ => {
                let mut view = memory
                    .parallel_view(&mut crate::parallel::Registry::default())
                    .unwrap();
                view.write(BASE, &[3]).unwrap();
                drop(view);
                memory.publish_joined().unwrap();
            }
        }
        assert_eq!(memory.read_array::<1>(BASE).unwrap(), [3]);
        assert_eq!(memory.resident_bytes(), PAGE_SIZE as usize);
        assert_eq!(a.current(), PAGE_SIZE as usize);
        assert_eq!(b.current(), PAGE_SIZE as usize);
        let mut original = [0];
        cache.bytes.copy_read(0, &mut original);
        assert_eq!(original, [9]);
        drop(memory);
        assert_eq!(b.current(), 0);
        drop(cache);
        assert_eq!(a.current(), 0);
    }
}

#[test]
fn failed_private_cow_preserves_the_cache_owner_and_can_retry_after_a_live_limit_change() {
    let a = MemoryCgroup::new(None);
    let b = MemoryCgroup::new(None);
    b.set_limit(0);
    let target = Arc::new(CgroupMemoryTarget::default());
    let _scope = target.scope();
    target.set(Some(a.clone()));
    let cache = CachePage::new();
    let mut memory = mapped(&cache, false);
    memory.read_array::<1>(BASE).unwrap();
    // Rebinding an RSS budget neither allocates a physical page nor migrates it.
    memory.set_total_limit(PAGE_SIZE as usize).unwrap();
    assert_eq!(a.current(), PAGE_SIZE as usize);
    target.set(Some(b.clone()));
    assert_eq!(memory.write_array(BASE, [1]), Err(MemoryError::Limit));
    assert_eq!(memory.read_array::<1>(BASE).unwrap(), [9]);
    assert_eq!(memory.resident_bytes(), PAGE_SIZE as usize);
    assert_eq!(b.current(), 0);
    let (origin, limit) = target.take_oom().unwrap();
    assert!(Arc::ptr_eq(&origin, &b) && Arc::ptr_eq(&limit, &b));
    b.set_limit(PAGE_SIZE as usize);
    memory.write_array(BASE, [1]).unwrap();
    assert_eq!(memory.read_array::<1>(BASE).unwrap(), [1]);
    assert_eq!(b.current(), PAGE_SIZE as usize);
}

#[test]
fn an_existing_root_cache_page_is_not_recharged_to_a_migrated_reader() {
    let target = Arc::new(CgroupMemoryTarget::default());
    let _scope = target.scope();
    let cache = CachePage::new();
    let root = mapped(&cache, true);
    root.read_array::<1>(BASE).unwrap();
    let b = MemoryCgroup::new(None);
    b.set_limit(0);
    target.set(Some(b.clone()));
    let moved = mapped(&cache, true);
    moved.read_array::<1>(BASE).unwrap();
    assert_eq!(b.current(), 0);
}

#[test]
fn a_first_access_private_write_accounts_for_both_cache_and_cow_storage() {
    for worker in [false, true] {
        let group = MemoryCgroup::new(None);
        group.set_limit(2 * PAGE_SIZE as usize);
        let target = Arc::new(CgroupMemoryTarget::default());
        target.set(Some(group.clone()));
        let _scope = target.scope();
        let cache = CachePage::new();
        let mut memory = mapped(&cache, false);
        if worker {
            let mut view = memory
                .parallel_view(&mut crate::parallel::Registry::default())
                .unwrap();
            view.write(BASE, &[1]).unwrap();
            drop(view);
            memory.publish_joined().unwrap();
        } else {
            memory.write_array(BASE, [1]).unwrap();
        }
        assert_eq!(group.current(), 2 * PAGE_SIZE as usize);
        assert_eq!(memory.resident_bytes(), PAGE_SIZE as usize);
        drop(memory);
        assert_eq!(group.current(), PAGE_SIZE as usize);
        drop(cache);
        assert_eq!(group.current(), 0);
    }
}

#[test]
fn eviction_hints_survive_other_groups_and_follow_moved_aliases() {
    let group = MemoryCgroup::new(None);
    let unrelated = MemoryCgroup::new(None);
    let target = Arc::new(CgroupMemoryTarget::default());
    let _scope = target.scope();
    target.set(Some(group.clone()));
    let cache = CachePage::owned_by(Some(group.clone()));
    let mut memory = mapped(&cache, true);
    memory.set_total_limit(1 << 28).unwrap();
    let pressure = memory.memory_pressure(None);
    let report = memory.memory_report();
    report.bind_read_waker(Arc::new(|_| {}));
    unrelated.register_reclaimer(&(report.0.clone() as Arc<dyn CgroupReclaim>));
    assert_eq!(memory.read_array::<1>(BASE).unwrap(), [9]);
    let moved = BASE + 10 * PAGE_SIZE;
    memory
        .remap(BASE, PAGE_SIZE, moved, PAGE_SIZE, true)
        .unwrap();
    assert_eq!(memory.read_array::<1>(moved).unwrap(), [9]);
    assert!(cache.owners.mark_reclaimed());
    cache.owners.invalidate_evicted_cache();
    let stale = memory.owner.frames[memory.owner.pages[&moved]]
        .as_ref()
        .unwrap()
        .charge
        .clone();
    assert!(stale.evicted());
    for (i, controller) in [&unrelated, &group].into_iter().enumerate() {
        let wait = controller.release_mappings(PAGE_SIZE as usize).unwrap();
        assert!(memory.activate_proc_reads() && wait.ready());
        let current = &memory.owner.frames[memory.owner.pages[&moved]]
            .as_ref()
            .unwrap()
            .charge;
        assert_eq!(Arc::ptr_eq(&stale, current), i == 0);
        assert_eq!(pressure.scanned_pages(), 1 + i as u64);
    }
}

#[test]
fn stale_target_cannot_revoke_reused_address_or_private_copy() {
    let group = MemoryCgroup::new(None);
    let target = Arc::new(CgroupMemoryTarget::default());
    let _scope = target.scope();
    target.set(Some(group.clone()));
    let cache = CachePage::new();
    let mut memory = mapped(&cache, true);
    let report = memory.memory_report();
    report.bind_read_waker(Arc::new(|_| {}));
    assert_eq!(memory.read_array::<1>(BASE).unwrap(), [9]);
    assert!(cache.owners.mark_reclaimed());
    cache.owners.invalidate_evicted_cache();
    memory.unmap(BASE, PAGE_SIZE).unwrap();
    let next = CachePage::new();
    memory
        .map_backed(BASE, vec![next.clone()], false, Permissions::RW, false)
        .unwrap();
    memory.write(BASE, &[47]).unwrap();
    let wait = group.release_mappings(PAGE_SIZE as usize).unwrap();
    assert!(memory.activate_proc_reads() && wait.ready());
    assert_eq!(memory.read_array::<1>(BASE).unwrap(), [47]);
    let mut original = [0];
    next.bytes.copy_read(0, &mut original);
    assert_eq!(original, [9]);
}

#[test]
fn one_eviction_inspects_only_its_alias_in_a_populated_address_space() {
    let group = MemoryCgroup::new(None);
    let target = Arc::new(CgroupMemoryTarget::default());
    let _scope = target.scope();
    target.set(Some(group.clone()));
    let cache = CachePage::new();
    let mut memory = mapped(&cache, true);
    memory.set_total_limit(1 << 28).unwrap();
    let pressure = memory.memory_pressure(None);
    let report = memory.memory_report();
    report.bind_read_waker(Arc::new(|_| {}));

    let count = 2048;
    memory
        .map(BASE + PAGE_SIZE, count * PAGE_SIZE, Permissions::RW)
        .unwrap();
    for n in 1..=count {
        memory.write(BASE + n * PAGE_SIZE, &[37]).unwrap();
    }
    assert_eq!(memory.read_array::<1>(BASE).unwrap(), [9]);
    assert_eq!(memory.resident_bytes() as u64, (count + 1) * PAGE_SIZE);
    assert!(cache.owners.mark_reclaimed());
    cache.owners.invalidate_evicted_cache();
    let wait = group.release_mappings(PAGE_SIZE as usize).unwrap();
    assert!(memory.activate_proc_reads() && wait.ready());
    assert_eq!(pressure.scanned_pages(), 1);
    assert_eq!(memory.resident_bytes() as u64, count * PAGE_SIZE);
    for n in 1..=count {
        assert_eq!(memory.read_array::<1>(BASE + n * PAGE_SIZE).unwrap(), [37]);
    }
}

struct File(Arc<Vec<Arc<CachePage>>>, usize);
impl PageBacking for File {
    fn refault_extent(&self) -> Option<(u64, u64)> {
        Some((self.0[0].identity, self.1 as u64 * PAGE_SIZE))
    }
    fn linear_mapping(&self) -> bool {
        true
    }
    fn reclaimed(&self, _: &MemoryCgroup) -> bool {
        true
    }
    fn mapped_residents(&self) -> Option<&MappedResidents> {
        Some(&self.0[self.1].owners)
    }
    fn shared_page(&self) -> Option<Arc<SharedPage>> {
        self.0[self.1].shared_page()
    }
    fn parallel_key(&self) -> Option<(u64, u64)> {
        self.0[self.1].parallel_key()
    }
    fn check(&self, _: u64) -> Result<(), MemoryError> {
        Ok(())
    }
    fn read(&self, off: usize, out: &mut [u8]) -> Result<(), MemoryError> {
        self.0[self.1].read(off, out)
    }
    fn write(&self, off: usize, bytes: &[u8]) -> Result<(), MemoryError> {
        self.0[self.1].write(off, bytes)
    }
    fn version(&self) -> u64 {
        0
    }
    fn writable(&self) -> bool {
        true
    }
    fn sync(&self) -> Result<(), MemoryError> {
        Ok(())
    }
    fn next_page(&self, n: u64) -> Result<Arc<dyn PageBacking>, MemoryError> {
        let i = self.1 + n as usize;
        if i >= self.0.len() {
            return Err(MemoryError::InvalidRange);
        }
        Ok(Arc::new(Self(self.0.clone(), i)))
    }
}

#[test]
fn fork_reloads_clean_private_file_pages_and_keeps_cow_and_shared_charges() {
    let p = PAGE_SIZE;
    for sparse in [false, true] {
        let raw: Arc<Vec<_>> = Arc::new((0..5).map(|_| CachePage::new()).collect());
        let mut parent = Memory::unprojected(1 << 24);
        if sparse {
            parent
                .map_linear(
                    BASE,
                    2 * p,
                    Arc::new(File(raw.clone(), 1)),
                    false,
                    Permissions::RW,
                    false,
                )
                .unwrap();
        } else {
            parent
                .map_backed(
                    BASE,
                    vec![
                        Arc::new(File(raw.clone(), 1)),
                        Arc::new(File(raw.clone(), 2)),
                    ],
                    false,
                    Permissions::RW,
                    false,
                )
                .unwrap();
        }
        parent
            .map_backed(
                BASE + 2 * p,
                vec![Arc::new(File(raw.clone(), 3))],
                true,
                Permissions::RW,
                false,
            )
            .unwrap();
        parent
            .map_backed(
                BASE + 3 * p,
                vec![raw[4].clone()],
                false,
                Permissions::R,
                false,
            )
            .unwrap();
        parent.write(BASE, &[33]).unwrap();
        for i in 1..4 {
            assert_eq!(parent.read_array::<1>(BASE + i * p), Ok([9]));
        }
        let mut child = parent.try_fork().unwrap();
        assert_eq!(parent.resident_bytes(), (4 * p) as usize);
        assert_eq!(child.resident_bytes(), (3 * p) as usize);
        assert_eq!(raw[2].owners.resident_count(), 1);
        parent.write(BASE, &[44]).unwrap();
        parent.write(BASE + 2 * p, &[55]).unwrap();
        raw[2].write(0, &[66]).unwrap();
        assert_eq!(child.read_array::<1>(BASE), Ok([33]));
        assert_eq!(child.read_array::<1>(BASE + 2 * p), Ok([55]));
        assert_eq!(child.read_array::<1>(BASE + p), Ok([66]));
        assert_eq!(child.resident_bytes(), (4 * p) as usize);
        assert_eq!(raw[2].owners.resident_count(), 2);
        child.write(BASE + p, &[77]).unwrap();
        assert_eq!(parent.read_array::<1>(BASE + p), Ok([66]));
        assert_eq!(child.read_array::<1>(BASE + p), Ok([77]));
    }
}

#[test]
fn forked_clean_file_fault_is_charged_against_the_original_budget() {
    let p = PAGE_SIZE as usize;
    let raw = Arc::new(vec![CachePage::new()]);
    let mut parent = Memory::unprojected(1 << 24);
    parent.set_total_limit(p).unwrap();
    parent
        .map_backed(
            BASE,
            vec![Arc::new(File(raw, 0))],
            false,
            Permissions::R,
            false,
        )
        .unwrap();
    assert_eq!(parent.read_array::<1>(BASE), Ok([9]));
    let child = parent.try_fork().unwrap();
    assert_eq!(child.resident_bytes(), 0);
    assert_eq!(child.read_array::<1>(BASE), Err(MemoryError::Limit));
    parent.unmap(BASE, PAGE_SIZE).unwrap();
    assert_eq!(child.read_array::<1>(BASE), Ok([9]));
    assert_eq!(child.resident_bytes(), p);
}

#[test]
fn sparse_budget_rebind_commits_file_links_only_after_all_charges() {
    let p = PAGE_SIZE;
    for shared in [false, true] {
        let raw: Arc<Vec<_>> = Arc::new((0..8).map(|_| CachePage::new()).collect());
        let source = Arc::new(File(raw.clone(), 2));
        let mut mm = Memory::unprojected(1 << 24);
        mm.map_linear(BASE, 6 * p, source, shared, Permissions::RW, false)
            .unwrap();
        for n in [1, 3] {
            assert_eq!(mm.read_array::<1>(BASE + n * p), Ok([9]));
        }
        assert!(mm.owner.pages.is_empty());
        let old = mm.owner.mm.account.clone();
        assert_eq!(mm.set_total_limit(p as usize), Err(MemoryError::Limit));
        assert!(mm.owner.pages.is_empty());
        assert_eq!(old.resident_bytes(), (2 * p) as usize);
        assert_eq!(raw[3].owners.resident_count(), 1);
        raw[3].owners.invalidate_evicted_cache();
        assert_eq!(old.resident_bytes(), p as usize);
        assert_eq!(mm.read_array::<1>(BASE + p), Ok([9]));
        mm.set_total_limit((2 * p) as usize).unwrap();
        assert!(mm.owner.pages.is_empty());
        assert_eq!(old.resident_bytes(), 0);
        assert_eq!(mm.resident_bytes(), (2 * p) as usize);
        for i in [3, 5] {
            assert_eq!(raw[i].owners.resident_count(), 1);
            raw[i].owners.invalidate_evicted_cache();
        }
        assert_eq!(mm.resident_bytes(), 0);
        assert_eq!(mm.read_array::<1>(BASE + 3 * p), Ok([9]));
        assert_eq!(raw[5].owners.resident_count(), 1);
        mm.unmap(BASE, 6 * p).unwrap();
        assert_eq!(mm.resident_bytes(), 0);
        assert_eq!(raw[5].owners.resident_count(), 0);
    }
}

#[test]
fn sparse_remap_keeps_file_offsets_and_one_cache_link_per_alias() {
    let n = 32;
    let p = PAGE_SIZE;
    let size = n * p;
    let dest = 1 << 32;
    for shared in [false, true] {
        let raw: Arc<Vec<_>> = Arc::new(
            (0..n + 8)
                .map(|i| {
                    let page = CachePage::new();
                    page.write(0, &[i as u8]).unwrap();
                    page
                })
                .collect(),
        );
        let source = || Arc::new(File(raw.clone(), 4)) as Arc<dyn PageBacking>;
        let mut mm = Memory::unprojected(1 << 24);
        mm.map_linear(BASE, size, source(), shared, Permissions::RW, false)
            .unwrap();
        assert_eq!(mm.read_array::<1>(BASE + 7 * p).unwrap(), [11]);
        assert_eq!(mm.read_array::<1>(BASE + 9 * p).unwrap(), [13]);
        mm.protect(BASE, size, Permissions::R).unwrap();
        assert_eq!(mm.read_array::<1>(BASE + 9 * p).unwrap(), [13]);
        assert_eq!(raw[13].owners.resident_count(), 1);
        mm.map(dest, p, Permissions::RW).unwrap();
        assert_eq!(
            mm.remap(BASE, size, dest, size, false),
            Err(MemoryError::Overlap(dest))
        );
        assert_eq!(mm.read_array::<1>(BASE + 7 * p).unwrap(), [11]);
        mm.remap(BASE, size, dest, size, true).unwrap();
        assert!(mm.owner.pages.is_empty());
        mm.map(BASE, size, Permissions::RW).unwrap();
        // No access to the moved page before eviction may be required
        // to make the new target visible to reclaim.
        raw[11].owners.invalidate_evicted_cache();
        assert_eq!(mm.owner.mm.account.targets.take_addresses(), [dest + 7 * p]);
        assert_eq!(mm.read_array::<1>(BASE + 7 * p).unwrap(), [0]);
        assert_eq!(mm.read_array::<1>(dest + 7 * p).unwrap(), [11]);
        assert_eq!(mm.read_array::<1>(dest + 9 * p).unwrap(), [13]);
        assert_eq!(raw[13].owners.resident_count(), 1);
        let alias = dest * 2;
        mm.map_linear(alias, size, source(), shared, Permissions::R, false)
            .unwrap();
        assert_eq!(mm.read_array::<1>(alias + 9 * p).unwrap(), [13]);
        assert_eq!(raw[13].owners.resident_count(), 2);
        let third = dest * 3;
        mm.remap(dest + 9 * p, p, third, p, false).unwrap();
        assert_eq!(mm.read_array::<1>(third).unwrap(), [13]);
        assert_eq!(raw[13].owners.resident_count(), 2);
        mm.protect(third, p, Permissions::RW).unwrap();
        mm.write_array(third, [97]).unwrap();
        assert_eq!(
            mm.read_array::<1>(alias + 9 * p).unwrap(),
            if shared { [97] } else { [13] }
        );
        assert_eq!(raw[13].owners.resident_count(), if shared { 2 } else { 1 });
        drop(mm);
        assert_eq!(raw[13].owners.resident_count(), 0);
    }
}

#[test]
fn evicted_linear_extents_refault_with_original_offsets_and_isolate_cow() {
    let group = MemoryCgroup::new(None);
    let target = Arc::new(CgroupMemoryTarget::default());
    let _scope = target.scope();
    target.set(Some(group.clone()));
    let mut mm = Memory::default();
    mm.set_total_limit(128 << 20).unwrap();
    let domain = MemoryPressure::physical(Arc::new(|| crate::PressureMemory {
        total: 128 << 20,
        free: 96 << 20,
        available: 96 << 20,
    }));
    assert!(mm
        .owner
        .mm
        .account
        .total
        .as_ref()
        .unwrap()
        .pressure
        .set(domain)
        .is_ok());
    let raw = Arc::new(
        (0..96)
            .map(|i| {
                let page = CachePage::new();
                page.write(0, &[i as u8]).unwrap();
                page
            })
            .collect::<Vec<_>>(),
    );
    let at = |i: u64| BASE + i * PAGE_SIZE;
    // Two contiguous virtual runs point at disjoint original offsets.
    let objects = (0..64)
        .map(|i| {
            Arc::new(File(raw.clone(), if i < 32 { i } else { i + 16 })) as Arc<dyn PageBacking>
        })
        .collect();
    mm.map_backed(BASE, objects, false, Permissions::RW, false)
        .unwrap();
    mm.protect(at(16), 16 * PAGE_SIZE, Permissions::R).unwrap();
    let report = mm.memory_report();
    report.bind_read_waker(Arc::new(|_| {}));
    let mut registry = crate::parallel::Registry::default();
    let view = mm.parallel_view(&mut registry).unwrap();
    for i in 0..64 {
        assert_eq!(
            view.read_array::<1>(at(i)).unwrap(),
            [if i < 32 { i as u8 } else { i as u8 + 16 }]
        );
    }
    drop(view);
    mm.publish_joined().unwrap();
    mm.write_array(at(48), [237]).unwrap();
    for page in raw.iter() {
        if page.owners.mark_reclaimed() {
            page.owners.invalidate_evicted_cache();
        }
    }
    let wait = group.release_mappings(PAGE_SIZE as usize).unwrap();
    assert!(mm.activate_proc_reads() && wait.ready());
    assert_eq!(mm.owner.pages.len(), 1);
    assert_eq!(mm.resident_bytes(), PAGE_SIZE as usize);
    assert_eq!(mm.read_array::<1>(at(48)).unwrap(), [237]);
    let view = mm.parallel_view(&mut registry).unwrap();
    let Err(MemoryError::Pending(miss)) = view.read_array::<1>(at(45)) else {
        panic!("cold file page")
    };
    drop(view);
    mm.publish_joined().unwrap();
    assert!(mm.activate_proc_reads() && miss.wait.ready());
    let mut view = mm.parallel_view(&mut registry).unwrap();
    assert_eq!(view.read_array::<1>(at(45)).unwrap(), [61]);
    assert!(matches!(
        view.write_array(at(19), [1]),
        Err(MemoryError::Permission { .. })
    ));
    drop(view);
    mm.publish_joined().unwrap();
    let child = mm.try_fork().unwrap();
    for i in 0..64 {
        let value = match i {
            0..=31 => i,
            48 => 237,
            _ => i + 16,
        };
        assert_eq!(child.read_array::<1>(at(i)).unwrap(), [value as u8]);
    }
}

#[test]
fn physical_translation_reclaim_requires_low_watermark_and_complete_join() {
    use core::sync::atomic::{AtomicUsize, Ordering::Relaxed};
    #[derive(Default)]
    struct Roots {
        dropped: AtomicUsize,
        targeted: AtomicUsize,
    }
    impl crate::ExecutionState for Roots {
        fn invalidate_instructions(&self) {}
        fn reclaim_joined_translations(&self) -> bool {
            self.dropped.fetch_add(1, Relaxed);
            true
        }
        fn release_joined_mappings(&self, _: core::ops::Range<u64>) {
            self.targeted.fetch_add(1, Relaxed);
        }
    }
    let group = MemoryCgroup::new(None);
    let target = Arc::new(CgroupMemoryTarget::default());
    let _scope = target.scope();
    target.set(Some(group.clone()));
    let free = Arc::new(AtomicUsize::new(64 << 20));
    let source = free.clone();
    let domain = MemoryPressure::physical(Arc::new(move || crate::PressureMemory {
        total: 128 << 20,
        free: source.load(Relaxed),
        available: source.load(Relaxed),
    }));
    let low = domain.watermarks()[1];
    let cache = CachePage::new();
    let mut mm = mapped(&cache, true);
    mm.set_total_limit(128 << 20).unwrap();
    assert!(mm
        .owner
        .mm
        .account
        .total
        .as_ref()
        .unwrap()
        .pressure
        .set(domain)
        .is_ok());
    let anon = BASE * 4;
    mm.map(anon, 128 * PAGE_SIZE, Permissions::RW).unwrap();
    let roots = Arc::new(Roots::default());
    mm.get_or_init_execution_state(|| Ok(roots.clone()))
        .unwrap();
    let mut registry = crate::parallel::Registry::default();
    registry.use_fastmem();
    let report = mm.memory_report();
    report.bind_read_waker(Arc::new(|_| {}));
    let mut view = mm.parallel_view(&mut registry).unwrap();
    for n in 0..128u64 {
        view.write_array(anon + n * PAGE_SIZE, [n as u8]).unwrap();
    }
    drop(view);
    mm.publish_joined().unwrap();
    let resident = mm.resident_bytes();
    assert_eq!(resident, 128 * PAGE_SIZE as usize);
    for (available, dropped, targeted) in [(low, 0, 1), (low - 1, 1, 1), (low, 1, 2)] {
        free.store(available, Relaxed);
        let view = mm.parallel_view(&mut registry).unwrap();
        assert_eq!(view.read_array::<1>(BASE).unwrap(), [9]);
        assert!(cache.owners.mark_reclaimed());
        cache.owners.invalidate_evicted_cache();
        for n in 0..128u64 {
            assert_eq!(
                view.read_array::<1>(anon + n * PAGE_SIZE).unwrap(),
                [n as u8]
            );
        }
        let wait = group.release_mappings(PAGE_SIZE as usize).unwrap();
        let before = roots.dropped.load(Relaxed);
        assert!(!mm.activate_proc_reads());
        assert_eq!(roots.dropped.load(Relaxed), before);
        drop(view);
        mm.publish_joined().unwrap();
        assert!(mm.activate_proc_reads() && wait.ready());
        assert_eq!(roots.dropped.load(Relaxed), dropped);
        assert_eq!(roots.targeted.load(Relaxed), targeted);
        assert_eq!(mm.resident_bytes(), resident);
        assert_eq!(
            mm.owner
                .software_cache
                .as_ref()
                .unwrap()
                .anonymous_frame_cached(anon),
            available >= low
        );
    }
}
