// SPDX-License-Identifier: GPL-3.0-or-later
//! Read-only mm metadata. Reports retain accounting and shared layout, never
//! a guest byte actor, a Memory Arc, a physical page, or an execution View.
use super::region_layout::RegionLayout;
use super::*;
use alloc::sync::Arc;
use trames_shared::state::{SingleWriter, Slot};
use trames_shared::Published;

/// Main ELF file ranges after applying its load bias.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ExecutableRanges {
    pub code: (u64, u64),
    pub data: (u64, u64),
    pub start_brk: u64,
}

impl ExecutableRanges {
    pub fn text_bytes(self) -> u64 {
        self.code
            .1
            .next_multiple_of(PAGE_SIZE)
            .saturating_sub(self.code.0 & !(PAGE_SIZE - 1))
    }
}

/// Original image bytes, independent of argv/envp pointer-array edits. These
/// ranges describe guest addresses only; observing them touches no guest page.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ImageRanges {
    pub executable: ExecutableRanges,
    pub arguments: (u64, u64),
    pub environment: (u64, u64),
    pub start_stack: u64,
}
#[derive(Clone)]
pub struct MemoryReport(pub(super) Arc<Report>);
pub(super) struct Report {
    identity: u64,
    pub(super) weak: alloc::sync::Weak<Report>,
    retired: core::sync::atomic::AtomicBool,
    pub(super) process_reaped: core::sync::atomic::AtomicBool,
    state: Slot<Arc<Layout>>,
    pub(super) smaps: Published<smaps::Requests>,
    pub(super) transfers: Published<process_transfer::Transfers>,
    pub(super) demands: Published<crate::anonymous::Demands>,
    pub(super) controls: Published<mm_control::Controls>,
    pub(super) reads: Published<read_export::Reads>,
    pub(super) reclaims: Published<cgroup_memory::reclaim::Requests>,
    pub(super) read_waker: Slot<Option<read_export::ReadWaker>>,
}
struct Layout {
    regions: Arc<SingleWriter<RegionLayout>>,
    account: Arc<Account>,
    vm_sizes: Slot<Option<(u64, VmSizes)>>,
    maps: Slot<Option<CachedMaps>>,
}
struct CachedMaps {
    revision: u64,
    stack: Option<u64>,
    bytes: Arc<[u8]>,
}
impl Layout {
    fn unregister(&self, report: &Report) {
        if let Some(domain) = self.account.total.as_ref().and_then(|t| t.pressure.get()) {
            domain.unregister_report(report);
        }
    }

    fn new(regions: Arc<SingleWriter<RegionLayout>>, account: Arc<Account>) -> Self {
        Self {
            regions,
            account,
            vm_sizes: Default::default(),
            maps: Default::default(),
        }
    }
}

impl Mm {
    #[inline]
    pub(super) fn observed(&self) -> Option<&MemoryReport> {
        self.report.get()?.as_ref()
    }

    // A demand can come from a vCPU with no proc reader. Publish once for
    // the whole address space. No mapping generation participates in lookup.
    pub(super) fn service(&self) -> Option<&MemoryReport> {
        let (slot, first) = self.report.get_or_publish_with_status(|| {
            Some(MemoryReport(Arc::new_cyclic(|weak| Report {
                identity: self.identity,
                weak: weak.clone(),
                retired: core::sync::atomic::AtomicBool::new(false),
                process_reaped: core::sync::atomic::AtomicBool::new(false),
                state: Slot::new(Arc::new(Layout::new(
                    self.region_layout.clone(),
                    self.account.clone(),
                ))),
                smaps: Published::new(),
                transfers: Published::new(),
                demands: Published::new(),
                controls: Published::new(),
                reads: Published::new(),
                reclaims: Published::new(),
                read_waker: Slot::new(None),
            })))
        });
        let report = slot.as_ref()?;
        if first {
            self.account.bind_reclaimer(&report.0);
        }
        Some(report)
    }

    // Account replacement is exclusive with hardware and service borrowers.
    // Preserve open observers and attach them to the new residency authority.
    pub(super) fn rebind_report(&self) {
        if let Some(report) = self.observed().filter(|report| report.alive()) {
            let layout = Arc::new(Layout::new(
                self.region_layout.clone(),
                self.account.clone(),
            ));
            report.0.state.replace(layout).unregister(&report.0);
            self.account.bind_reclaimer(&report.0);
        }
    }
}

impl Drop for Original {
    fn drop(&mut self) {
        // A CPU can retain the mm identity after the last process has
        // dropped its mappings. It may no longer fault in those pages.
        drop(self.mm.mappings.take());
        // A retained CPU may race the first request with the last owner.
        // Either drain its queue or close the empty slot before it can publish.
        if let Some(report) = self.mm.report.get_or_publish(|| None) {
            report.close(&self.mm, false);
        }
    }
}

impl Memory {
    pub(super) fn invalidate_report_layout_cache(&self) {
        if let Some(report) = self.owner.mm.observed() {
            let layout = report.0.state.load();
            drop(layout.maps.replace(None));
            layout.vm_sizes.replace(None);
        }
    }
    /// Match an already-published original mm without rebuilding unrelated
    /// layout metadata during a pending reader's target lookup.
    pub fn has_memory_report(&self, report: &MemoryReport) -> bool {
        if let Some(shared) = self.owner.shared() {
            return shared.borrow().has_memory_report(report);
        }
        self.owner
            .mm
            .observed()
            .is_some_and(|current| current.same_resource(report))
    }
    /// A Runtime may explicitly run an exited image again. An old borrower
    /// must never submit its faults to a new image with the same numerical id.
    pub fn renew_memory_report(&mut self) -> Result<(), MemoryError> {
        if let Some(shared) = self.owner.shared() {
            return shared.borrow_mut().renew_memory_report();
        }
        if self
            .owner
            .mm
            .observed()
            .is_some_and(|report| !report.alive())
        {
            if Arc::get_mut(&mut self.owner.mm).is_none() {
                return Err(MemoryError::BackingIo(16));
            }
            // No registration can survive retirement. Restore eligibility
            // through the same fallible native transition as registration.
            self.set_native_control(None, Some(false))?;
            let mm = Arc::get_mut(&mut self.owner.mm).expect("joined service");
            drop(mm.userfaults.take());
            drop(mm.report.take());
        }
        Ok(())
    }
    /// One checked page fragment through the same translation/region access as
    /// CPU reads. File/shmem pages are excluded; private COW pages are accepted.
    pub fn read_proc_chunk(&self, address: u64, out: &mut [u8]) -> Result<(), MemoryError> {
        if let Some(shared) = self.owner.shared() {
            return shared.borrow().read_proc_chunk(address, out);
        }
        let address = address & 0x00ffffffffffffff;
        if out.len() > (PAGE_SIZE - address % PAGE_SIZE) as usize {
            return Err(MemoryError::InvalidRange);
        }
        if out.is_empty() {
            return Ok(());
        }
        let page = self.page_for_access(address, out.len(), Access::Read)?;
        if !page.proc_anonymous() {
            return Err(MemoryError::BackingIo(95));
        }
        page.read_bytes((address % PAGE_SIZE) as usize, out)
    }
    /// Set by the shared Linux image builder after packing the entry stack.
    /// Fork inherits the ranges; exec builds a fresh Memory/image identity.
    pub fn set_image_ranges(&mut self, ranges: ImageRanges) {
        if let Some(shared) = self.owner.shared() {
            return shared.borrow_mut().set_image_ranges(ranges);
        }
        self.owner
            .mm
            .region_layout
            .edit(|layout| layout.image = Some(ranges));
    }
    /// Opening an observer and accepting the first page request select the
    /// very same lifetime. Cached CPU translations hold neither one alive.
    pub fn memory_report(&self) -> MemoryReport {
        if let Some(shared) = self.owner.shared() {
            return shared.borrow().memory_report();
        }
        self.owner.mm.service().expect("live original").clone()
    }
    /// The last logical mm owner has exited or exec'd. Physical custody may
    /// remain for an already accepted guarded borrower; proc readers must not
    /// mistake that retirement reference for a live Linux address space.
    /// Call only at the existing last-owner lifecycle boundary. No guest bytes
    /// or execution View are inspected or released here.
    pub fn retire_memory_report(&self) {
        if let Some(shared) = self.owner.shared() {
            return shared.borrow().retire_memory_report();
        }
        let mm = &self.owner.mm;
        mm.service().expect("live original").close(mm, true);
    }
}
impl Page {
    pub(super) fn proc_anonymous(&self) -> bool {
        self.backing
            .as_ref()
            .is_none_or(|b| !b.shared && b.private_copy)
    }
}
impl MemoryReport {
    pub(crate) fn reclaim_generation(&self) -> (u64, u64) {
        self.0.state.load().account.reclaim_generation()
    }
    fn close(&self, mm: &Mm, reusable: bool) {
        if self.0.retired.swap(true, Ordering::Relaxed) {
            return;
        }
        let state = self.0.state.load();
        state.unregister(&self.0);
        if reusable {
            // Explicit retirement can precede another execution of this mm.
            // Bare destruction has no future structural writer.
            let frozen = state.regions.read().clone();
            let final_layout = Arc::new(Layout::new(
                Arc::new(SingleWriter::new(frozen)),
                state.account.clone(),
            ));
            drop(self.0.state.replace(final_layout));
        }
        if let Some(faults) = mm.userfaults.as_ref() {
            faults.remove(0, ADDRESS_LIMIT, true, None);
        }
        self.retire_reads();
        self.finish_smaps(None);
        self.finish_transfers(None);
        self.finish_demands(None);
        self.finish_controls(None);
        self.finish_reclaims(None);
    }
    pub fn image_ranges(&self) -> Option<ImageRanges> {
        self.0.state.load().regions.read().image
    }
    /// Metadata observers do not keep a dead address space alive. CLONE_VM
    /// aliases retain the same original owner until its last Memory is gone.
    pub fn alive(&self) -> bool {
        !self.0.retired.load(Ordering::Relaxed)
    }
    pub fn identity(&self) -> u64 {
        self.0.identity
    }
    pub fn virtual_bytes(&self) -> u64 {
        self.0.state.load().regions.read().index.bytes()
    }
    pub fn resident_bytes(&self) -> usize {
        {
            let account = self.0.state.load().account.clone();
            account.resident_bytes()
        }
    }
    pub fn peak_resident_bytes(&self) -> usize {
        let account = self.0.state.load().account.clone();
        account.peak_bytes()
    }
    pub fn peak_with_residency(&self, resident: usize) -> usize {
        self.0.state.load().account.record_peak(resident)
    }
    /// Classify virtual ranges only on observation, once per layout revision.
    pub fn vm_sizes(&self) -> VmSizes {
        let layout = self.0.state.load();
        let regions = layout.regions.read();
        if let Some((revision, sizes)) = layout.vm_sizes.get() {
            if revision == regions.revision {
                return sizes;
            }
        }
        let sizes = regions.vm_sizes();
        layout.vm_sizes.replace(Some((regions.revision, sizes)));
        sizes
    }
    pub fn maps_at_root(&self, root: Option<&MappingRoot>) -> Arc<[u8]> {
        let Some(root) = root else {
            return self.maps();
        };
        let layout = self.0.state.load();
        let regions = layout.regions.read();
        regions.describe_maps(
            regions.image.map(|r| r.start_stack),
            true,
            Some(root),
            |_, _, _, _, _| {},
        )
    }
    pub fn maps(&self) -> Arc<[u8]> {
        let layout = self.0.state.load();
        let regions = layout.regions.read();
        let stack = regions.image.map(|r| r.start_stack);
        let hit = |slot: &Option<CachedMaps>| {
            slot.as_ref()
                .filter(|entry| entry.revision == regions.revision && entry.stack == stack)
                .map(|entry| entry.bytes.clone())
        };
        if let Some(bytes) = layout.maps.with(|slot| hit(slot)) {
            return bytes;
        }
        // Formatting and releasing a displaced buffer can both allocate.
        let bytes = regions.maps(stack);
        let (result, old) = layout.maps.with(|slot| {
            if let Some(current) = hit(slot) {
                return (current, None);
            }
            (
                bytes.clone(),
                slot.replace(CachedMaps {
                    revision: regions.revision,
                    stack,
                    bytes: bytes.clone(),
                }),
            )
        });
        drop(old);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn warm_admission_without_a_reader_or_fault_needs_no_service() {
        let mut m = Memory::default();
        m.map(0x10000, PAGE_SIZE, Permissions::RW).unwrap();
        let task = m.task_memory().unwrap();
        assert_eq!(task.read_array::<1>(0x10000), Ok([0]));
        assert!(m.owner.mm.observed().is_none());
        assert!(!m.has_software_translations());
        drop(m);
        assert!(task.mm().service().is_none());
        assert_eq!(
            task.mm().demand(0x20000, 21),
            MemoryError::Unmapped(0x20000)
        );
        let mut m = Memory::default();
        m.map(0x10000, PAGE_SIZE, Permissions::RW).unwrap();
        let view = m.parallel_view(&mut Default::default()).unwrap();
        assert_eq!(view.read_array::<1>(0x10000), Ok([0]));
        assert!(m.owner.mm.observed().is_none());
        drop(m);
        assert!(view.mm().service().is_none());
        assert_eq!(
            view.mm().demand(0x20000, 21),
            MemoryError::Unmapped(0x20000)
        );
    }

    #[test]
    fn first_concurrent_demand_and_last_structural_owner_have_one_terminal_state() {
        for _ in 0..32 {
            let m = Memory::default();
            let mm = &m.owner.mm.clone();
            let barrier = std::sync::Barrier::new(3);
            std::thread::scope(|scope| {
                let submit = || {
                    barrier.wait();
                    mm.demand(0x11000, 21)
                };
                let a = scope.spawn(submit);
                let b = scope.spawn(submit);
                barrier.wait();
                drop(m);
                for response in [a.join().unwrap(), b.join().unwrap()] {
                    match response {
                        MemoryError::Pending(fault) => assert!(fault.wait.ready()),
                        MemoryError::Unmapped(0x11000) => {}
                        other => panic!("late demand: {other:?}"),
                    }
                }
            });
            assert!(mm.observed().is_none_or(|report| !report.alive()));
            assert_eq!(mm.demand(0x11000, 21), MemoryError::Unmapped(0x11000));
        }
    }
    #[test]
    fn simultaneous_cache_misses_publish_one_snapshot_and_exit_freezes_metadata() {
        let mut memory = Memory::default();
        memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        memory.set_image_ranges(ImageRanges {
            start_stack: 0x1000,
            ..Default::default()
        });
        let report = memory.memory_report();
        let barrier = std::sync::Barrier::new(8);
        std::thread::scope(|scope| {
            let workers: Vec<_> = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        barrier.wait();
                        report.maps()
                    })
                })
                .collect();
            for worker in workers {
                assert!(Arc::ptr_eq(&worker.join().unwrap(), &report.maps()));
            }
        });
        let before = report.maps();
        memory.retire_memory_report();
        memory.set_image_ranges(ImageRanges::default());
        memory.unmap(0x1000, PAGE_SIZE).unwrap();
        assert_eq!(report.maps(), before);
        assert_eq!(report.image_ranges().unwrap().start_stack, 0x1000);
        memory.renew_memory_report().unwrap();
        assert_eq!(
            memory.memory_report().image_ranges().unwrap().start_stack,
            0
        );
    }
    #[test]
    fn compact_layout_matches_page_and_reservation_oracle_across_virtual_edits() {
        let mut memory = Memory::default();
        let report = memory.memory_report();
        // The oracle knows only successful calls. In particular it never
        // reads the production layout to reconstruct unbacked reservations.
        fn check(
            memory: &Memory,
            pages: &BTreeMap<u64, (Permissions, bool)>,
        ) -> Vec<(u64, u64, Permissions)> {
            let mut regions: Vec<(u64, u64, Permissions)> = Vec::new();
            for (&address, &(p, guard)) in pages {
                assert_eq!(
                    memory
                        .page_for_access_unchecked(address)
                        .map(|page| page.permissions),
                    (!guard).then_some(p)
                );
                if let Some(last) = regions.last_mut() {
                    if last.1 == address && last.2 == p {
                        last.1 += PAGE_SIZE;
                        continue;
                    }
                }
                regions.push((address, address + PAGE_SIZE, p));
            }
            assert_eq!(memory.regions(), regions);
            assert_eq!(
                memory.mapped_bytes(),
                pages.values().filter(|(_, guard)| !guard).count() * PAGE_SIZE as usize
            );
            regions
        }
        let mut pages = BTreeMap::new();
        let mut seed = 0x1234_5678_9abc_def0u64;
        for _ in 0..3000 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            let base = (1 + (seed >> 3) % 64) * PAGE_SIZE;
            let len = (1 + (seed >> 12) % 7) * PAGE_SIZE;
            let permissions = [
                Permissions::NONE,
                Permissions::R,
                Permissions::RW,
                Permissions::RX,
            ][(seed >> 20) as usize & 3];
            let span = (base..base + len).step_by(PAGE_SIZE as usize);
            let result = match seed & 7 {
                0 => memory.map(base, len, permissions),
                1 => memory.map_fixed(base, len, permissions),
                2 => memory.protect(base, len, permissions),
                3 => memory.reserve(base, len, true),
                4 => memory.unmap(base, len),
                5 => memory.discard(base, len),
                6 => memory.remap(base, PAGE_SIZE, 0x100000 + base, PAGE_SIZE, true),
                _ => {
                    let mut fork = memory.clone();
                    fork.map_fixed(base, len, permissions).unwrap();
                    let mut copied = pages.clone();
                    copied.extend(span.clone().map(|a| (a, (permissions, false))));
                    check(&fork, &copied);
                    Ok(())
                }
            };
            if result.is_ok() {
                match seed & 7 {
                    0 | 1 => pages.extend(span.map(|a| (a, (permissions, false)))),
                    2 => {
                        for a in span {
                            let old = pages.get_mut(&a).unwrap();
                            *old = (permissions, old.1 && permissions == Permissions::NONE);
                        }
                    }
                    3 => pages.extend(span.map(|a| (a, (Permissions::NONE, true)))),
                    4 => {
                        for a in span {
                            pages.remove(&a);
                        }
                    }
                    6 => {
                        let moved = pages.remove(&base).unwrap();
                        pages.insert(0x100000 + base, moved);
                    }
                    _ => {}
                }
            }
            let expected = check(&memory, &pages);
            memory.memory_report();
            let layout = report.0.state.load();
            assert_eq!(layout.regions.read().index.regions(), expected);
            assert_eq!(
                report.virtual_bytes(),
                expected.iter().map(|r| r.1 - r.0).sum::<u64>()
            );
        }
    }

    #[test]
    fn published_layout_retains_compact_value_across_materialization_fork_and_failed_edits() {
        let mut memory = Memory::default();
        let huge = PAGE_SIZE * 1_048_576;
        memory.map(0x1000, huge, Permissions::RW).unwrap();
        let report = memory.memory_report();
        let original = memory.regions();
        let maps = report.maps();
        let regions = memory.owner.mm.region_layout.clone();
        memory.write(0x1000, b"x").unwrap();
        memory.discard(0x1000, PAGE_SIZE).unwrap();
        memory.memory_report();
        assert!(Arc::ptr_eq(&regions, &memory.owner.mm.region_layout));
        assert!(Arc::ptr_eq(&maps, &report.maps()));
        assert_eq!(
            memory.protect(huge, PAGE_SIZE * 2, Permissions::R),
            Err(MemoryError::Unmapped(huge + PAGE_SIZE))
        );
        assert!(Arc::ptr_eq(&regions, &memory.owner.mm.region_layout));
        let mut fork = memory.clone();
        fork.protect(0x1000, PAGE_SIZE, Permissions::R).unwrap();
        assert_eq!(
            memory.regions(),
            vec![(0x1000, 0x1000 + huge, Permissions::RW)]
        );
        memory.reserve(0x1000, PAGE_SIZE, true).unwrap();
        memory.memory_report();
        assert_eq!(original, vec![(0x1000, 0x1000 + huge, Permissions::RW)]);
        assert_eq!(report.virtual_bytes(), huge);
        assert_eq!(
            memory.regions(),
            [
                (0x1000, 0x2000, Permissions::NONE),
                (0x2000, 0x1000 + huge, Permissions::RW)
            ]
        );
    }
    #[test]
    fn concurrent_report_reads_follow_live_layout_and_fork_remains_separate() {
        let mut memory = Memory::default();
        memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        let report = memory.memory_report();
        let regions = memory.owner.mm.region_layout.clone();
        let done = Arc::new(core::sync::atomic::AtomicBool::new(false));
        let reader = {
            let done = done.clone();
            let report = report.clone();
            std::thread::spawn(move || {
                while !done.load(Ordering::Relaxed) {
                    let maps = report.maps();
                    let text = core::str::from_utf8(&maps).unwrap();
                    assert!(text.contains("00001000-00002000"));
                    assert!(matches!(report.virtual_bytes(), PAGE_SIZE | 8192));
                    assert!(matches!(report.vm_sizes().data, PAGE_SIZE | 8192));
                }
            })
        };
        let mut fork = memory.clone();
        let child = fork.memory_report();
        for _ in 0..1000 {
            memory.map(0x4000, PAGE_SIZE, Permissions::RW).unwrap();
            assert!(memory.memory_report().same_resource(&report));
            memory.unmap(0x4000, PAGE_SIZE).unwrap();
        }
        done.store(true, Ordering::Relaxed);
        reader.join().unwrap();
        assert!(Arc::ptr_eq(&regions, &memory.owner.mm.region_layout));
        assert!(!Arc::ptr_eq(&regions, &fork.owner.mm.region_layout));
        fork.unmap(0x1000, PAGE_SIZE).unwrap();
        assert_eq!(child.virtual_bytes(), 0);
        assert_eq!(report.virtual_bytes(), PAGE_SIZE);
    }

    #[test]
    #[ignore = "release-only 20k VMA timing; run explicitly on an idle host"]
    fn fragmented_mapping_retirement_benchmark() {
        let mut memory = Memory::default();
        let report = memory.memory_report();
        for i in 0..20_000 {
            memory
                .map((2 * i + 1) * PAGE_SIZE, PAGE_SIZE, Permissions::RW)
                .unwrap();
            memory.memory_report();
        }
        assert_eq!(memory.regions().len(), 20_000);
        let start = trames_shared::time::Instant::now();
        for i in 0..20_000 {
            memory.unmap((2 * i + 1) * PAGE_SIZE, PAGE_SIZE).unwrap();
            memory.memory_report();
        }
        let elapsed = start.elapsed();
        trames_shared::eprintln!("20k fragmented munmap + report: {elapsed:?}");
        assert_eq!(report.virtual_bytes(), 0);
        assert!(memory.regions().is_empty());
        assert!(
            elapsed < core::time::Duration::from_millis(50),
            "{elapsed:?}"
        );
    }

    #[test]
    #[ignore = "layout publication timing; run with --release --nocapture"]
    fn mapping_report_publication_benchmark() {
        let mut memory = Memory::default();
        let pages = 65_536;
        memory
            .map(0x10000, PAGE_SIZE * pages, Permissions::R)
            .unwrap();
        // Same descriptor population as a large file mapping, without reading
        // or allocating its bytes. Each tiny edit must publish current proc maps.
        memory.materialize_descriptors(0x10000, (PAGE_SIZE * pages) as usize);
        let report = memory.memory_report();
        let began = trames_shared::time::Instant::now();
        for _ in 0..200 {
            memory.map(0x20000000, PAGE_SIZE, Permissions::RW).unwrap();
            memory.memory_report();
            assert_eq!(report.virtual_bytes(), (pages + 1) * PAGE_SIZE);
            memory.unmap(0x20000000, PAGE_SIZE).unwrap();
            memory.memory_report();
        }
        std::println!(
            "layout publication: 400 edits, {pages} page descriptors, {} us",
            began.elapsed().as_micros()
        );
        assert_eq!(
            memory.regions(),
            vec![(0x10000, 0x10000 + pages * PAGE_SIZE, Permissions::R)]
        );
    }
    #[test]
    fn jit_writes_and_residency_preserve_published_layout_until_mapping_changes() {
        let mut memory = Memory::default();
        memory
            .map(
                0x1000,
                PAGE_SIZE,
                Permissions {
                    read: true,
                    write: true,
                    execute: true,
                },
            )
            .unwrap();
        memory.map(0x3000, PAGE_SIZE * 32, Permissions::RW).unwrap();
        let report = memory.memory_report();
        let original = report.0.state.load();
        let maps = report.maps();
        let code = memory.instruction_revision();
        for value in 0..64 {
            memory.write(0x1000, &[value]).unwrap();
            memory.write(0x3000 + value as u64, &[value]).unwrap();
            memory.memory_report();
        }
        let mut registry = Default::default();
        let mut view = memory.parallel_view(&mut registry).unwrap();
        view.write(0x1000, &[99]).unwrap();
        drop(view);
        memory.publish_joined().unwrap();
        memory.memory_report();
        assert_ne!(memory.instruction_revision(), code);
        assert!(Arc::ptr_eq(&original, &report.0.state.load()));
        assert!(Arc::ptr_eq(&maps, &report.maps()));
        assert_eq!(report.resident_bytes(), PAGE_SIZE as usize * 2);

        memory.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
        memory.memory_report();
        assert!(Arc::ptr_eq(&original, &report.0.state.load()));
        assert!(!Arc::ptr_eq(&maps, &report.maps()));
        assert!(String::from_utf8_lossy(&report.maps()).contains("r-xp"));
        memory.unmap(0x3000, PAGE_SIZE * 32).unwrap();
        memory.memory_report();
        assert_eq!(report.virtual_bytes(), PAGE_SIZE);
        memory.map_anonymous_live(0x50000, PAGE_SIZE).unwrap();
        memory.memory_report();
        assert_eq!(report.virtual_bytes(), PAGE_SIZE * 2);
    }

    #[test]
    fn mapping_generation_wrap_keeps_original_observers_and_updates_layout() {
        let mut memory = Memory::default();
        let report = memory.memory_report();
        assert!(report.maps().is_empty());
        assert_eq!(report.vm_sizes(), VmSizes::default());
        memory.owner.layout_revision = u64::MAX;
        memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        let current = memory.memory_report();
        assert!(current.same_resource(&report));
        assert!(report.alive());
        assert_eq!(report.virtual_bytes(), PAGE_SIZE);
        assert!(String::from_utf8_lossy(&report.maps()).contains("rw-p"));
    }

    #[test]
    fn rerunning_an_exited_image_does_not_revive_its_original_report() {
        let mut memory = Memory::default();
        memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        let old = memory.memory_report();
        let maps = old.maps();
        memory.retire_memory_report();
        assert!(!old.alive());
        memory.renew_memory_report().unwrap();
        let current = memory.memory_report();
        assert!(current.alive());
        assert!(!old.alive());
        memory.unmap(0x1000, PAGE_SIZE).unwrap();
        memory.memory_report();
        assert_eq!(current.virtual_bytes(), 0);
        assert!(current.maps().is_empty());
        assert_eq!(old.maps(), maps);
        assert_eq!(
            old.virtual_bytes(),
            PAGE_SIZE,
            "old observations remain in their original lifetime"
        );
    }
    #[test]
    fn proc_chunk_distinguishes_shmem_from_private_cow_on_owner_and_cpu_views() {
        let mut memory = Memory::default();
        memory
            .map_shared_anonymous(0x3000, PAGE_SIZE, Permissions::RW, false)
            .unwrap();
        memory.write(0x3000, b"back").unwrap();
        let object = memory.owner.frames[memory.frame(0x3000).unwrap()]
            .as_ref()
            .unwrap()
            .backing
            .as_ref()
            .unwrap()
            .object
            .clone();
        memory
            .map_backed(0x4000, vec![object], false, Permissions::RW, false)
            .unwrap();
        let mut out = [0; 4];
        assert_eq!(memory.read_array::<4>(0x4000).unwrap(), *b"back");
        assert_eq!(
            memory.read_proc_chunk(0x3000, &mut out),
            Err(MemoryError::BackingIo(95))
        );
        assert_eq!(
            memory.read_proc_chunk(0x4000, &mut out),
            Err(MemoryError::BackingIo(95))
        );
        let mut registry = Default::default();
        let mut view = memory.parallel_view(&mut registry).unwrap();
        assert_eq!(
            view.proc_read_chunk(0x3000, &mut out),
            Some(Err(MemoryError::BackingIo(95)))
        );
        assert_eq!(
            view.proc_read_chunk(0x4000, &mut out),
            Some(Err(MemoryError::BackingIo(95)))
        );
        view.write(0x4000, b"copy").unwrap();
        assert_eq!(view.proc_read_chunk(0x4000, &mut out), Some(Ok(())));
        assert_eq!(&out, b"copy");
        drop(view);
        memory.publish_joined().unwrap();
        assert_eq!(memory.read_proc_chunk(0x4000, &mut out), Ok(()));
        assert_eq!(
            memory.pin_read(0x4000, 4).unwrap().read(0, 4).unwrap(),
            b"copy"
        );
        assert!(memory.pin_read(0x3000, 4).is_err());
        // Reusing the incremental snapshot after dirty-journal drain preserves
        // the actual private-COW classification without re-reading its source.
        let view = memory.parallel_view(&mut registry).unwrap();
        assert_eq!(view.proc_read_chunk(0x4000, &mut out), Some(Ok(())));
        assert_eq!(&out, b"copy");
        assert_eq!(
            view.proc_read_chunk(0x3000, &mut out),
            Some(Err(MemoryError::BackingIo(95)))
        );
    }
    #[test]
    fn image_ranges_are_shared_metadata_without_guest_byte_authority_or_residency() {
        let mut memory = Memory::default();
        let report = memory.memory_report();
        assert_eq!(report.image_ranges(), None);
        let image = ImageRanges {
            executable: Default::default(),
            start_stack: 0,
            arguments: (0x1000, 0x1008),
            environment: (0x1008, 0x1010),
        };
        memory.set_image_ranges(image);
        assert_eq!(report.image_ranges(), Some(image));
        assert_eq!(
            report.resident_bytes(),
            0,
            "recording ranges does not touch any guest page"
        );
        let mut fork = memory.clone();
        assert_eq!(fork.memory_report().image_ranges(), Some(image));
        assert_ne!(fork.memory_report().identity(), report.identity());
        fork.set_image_ranges(ImageRanges {
            executable: Default::default(),
            start_stack: 0,
            arguments: (0x2000, 0x2008),
            environment: (0x2008, 0x2008),
        });
        assert_eq!(report.image_ranges(), Some(image));
        let mut shared = memory.share();
        shared.set_image_ranges(ImageRanges {
            executable: Default::default(),
            start_stack: 0,
            arguments: image.arguments,
            environment: (0x1010, 0x1020),
        });
        assert_eq!(report.image_ranges(), shared.memory_report().image_ranges());
        drop(shared);
        drop(memory);
        assert!(!report.alive());
    }
    #[test]
    fn retired_report_is_dead_while_an_accepted_guarded_view_keeps_physical_memory() {
        let mut memory = Memory::default();
        memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        memory.write(0x1000, &[7]).unwrap();
        let report = memory.memory_report();
        let mut borrower = memory.parallel_view(&mut Default::default()).unwrap();
        memory.retire_memory_report();
        memory.retire_memory_report();
        assert!(!report.alive());
        assert!(!memory.memory_report().alive());
        borrower.write(0x1000, &[8]).unwrap();
        assert_eq!(borrower.read_array::<1>(0x1000).unwrap(), [8]);
        drop(borrower);
        memory.publish_joined().unwrap();
        assert_eq!(memory.read_array::<1>(0x1000).unwrap(), [8]);
        assert!(!report.alive());
    }
    #[test]
    fn remote_metadata_reports_live_residency_without_becoming_a_byte_actor() {
        fn shared<T: Send + Sync>() {}
        shared::<MemoryReport>();
        let mut memory = Memory::default();
        memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        memory
            .map(0x4000, PAGE_SIZE * 2, Permissions::NONE)
            .unwrap();
        let report = memory.memory_report();
        assert_eq!(report.resident_bytes(), 0);
        assert_eq!(report.virtual_bytes(), PAGE_SIZE * 3);
        let mut view = memory
            .parallel_view(&mut parallel::Registry::default())
            .unwrap();
        // SAFETY: the report has no physical bytes or View; this is the sole
        // execution actor and Memory remains untouched until it is dropped.
        assert!(unsafe { view.try_exclusive_private() });
        view.write(0x1000, &[1]).unwrap();
        let remote = report.clone();
        std::thread::spawn(move || {
            assert_eq!(remote.resident_bytes(), PAGE_SIZE as usize);
            assert!(String::from_utf8_lossy(&remote.maps()).contains("rw-p"));
            assert!(String::from_utf8_lossy(&remote.maps()).contains("---p"));
        })
        .join()
        .unwrap();
        drop(view);
        memory.publish_joined().unwrap();
        memory.unmap(0x1000, PAGE_SIZE).unwrap();
        assert_eq!(report.resident_bytes(), 0);
        assert_eq!(
            report.virtual_bytes(),
            PAGE_SIZE * 2,
            "shared layout reaches existing observers without republication"
        );
        let current = memory.memory_report();
        assert_eq!(current.virtual_bytes(), PAGE_SIZE * 2);
        assert_eq!(current.identity(), report.identity());
        assert_eq!(
            report.virtual_bytes(),
            PAGE_SIZE * 2,
            "original mm publication reaches old observers"
        );
        assert_ne!(memory.clone().memory_report().identity(), report.identity());
        let peer = memory.share();
        drop(memory);
        assert!(report.alive());
        drop(peer);
        assert!(!report.alive());
    }
}
