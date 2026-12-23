// SPDX-License-Identifier: GPL-3.0-or-later
//! Direct reclaim for a resident kernel sharing a finite physical allocator
//! with user pages. No per-process quota is inferred from a physical grant.
use super::*;
use trames_shared::ResourceWait;

pub(super) struct Physical {
    root: Arc<MemoryCgroup>,
    grow: trames_shared::Published<Arc<dyn Fn(usize) -> bool + Send + Sync>>,
    // Children already admitted but not yet issued their first execution
    // view. They compete for the same physical heap as page faults.
    fork_views: AtomicUsize,
    // Only one resource walk at a time. No lock or borrowed state crosses
    // writeback, layout admission, or a return to the scheduler.
    active: AtomicBool,
    retry_below: AtomicUsize,
    pub(super) waiters: AtomicUsize,
}

impl Physical {
    pub(super) fn new() -> Self {
        Self {
            root: MemoryCgroup::new(None),
            grow: trames_shared::Published::new(),
            fork_views: AtomicUsize::new(0),
            active: AtomicBool::new(false),
            retry_below: AtomicUsize::new(usize::MAX),
            waiters: AtomicUsize::new(0),
        }
    }
    pub(super) fn reclaimed_pages(&self) -> u64 {
        // PhysicalCharge::drop propagates to this domain once, including
        // completions after writeback or the release of the last external pin.
        (self.root.reclaimed_bytes() / PAGE_SIZE as usize) as u64
    }
    pub(super) fn waiting(&self) -> bool {
        self.waiters.load(Ordering::Relaxed) != 0
    }
    pub(super) fn available(&self, free: usize) -> usize {
        free.saturating_sub(self.fork_views.load(Ordering::Relaxed))
    }
    fn extend(&self, missing: usize) -> bool {
        missing != 0 && self.grow.get().is_some_and(|grow| grow(missing))
    }
}

/// Account the unavoidable new execution table while constructing a child.
/// No user RSS is charged for kernel storage. The original heap still decides
/// every allocation; a forecast never substitutes for a fallible allocation.
pub(crate) struct ForkView {
    domain: Arc<MemoryPressure>,
    bytes: usize,
    #[cfg(any(feature = "software-execution", test))]
    projected: bool,
}

impl ForkView {
    pub(crate) fn begin(memory: &Memory) -> Result<Option<Self>, MemoryError> {
        let Some(domain) = memory
            .owner
            .mm
            .account
            .total
            .as_ref()
            .and_then(|t| t.pressure.get())
            .filter(|p| p.physical.is_some())
        else {
            return Ok(None);
        };
        let view = Self {
            domain: domain.clone(),
            bytes: 0,
            #[cfg(any(feature = "software-execution", test))]
            projected: memory.owner.has_arena() || memory.owner.projected(),
        };
        view.check()?;
        Ok(Some(view))
    }
    pub(crate) fn grow(&mut self, frames: usize, slots: usize) -> Result<(), MemoryError> {
        // One entry per descriptor actually inherited. Neither virtual
        // holes nor the length of an untouched mapping imply resident RAM.
        #[cfg(not(any(feature = "software-execution", test)))]
        {
            let _ = (frames, slots);
            self.check()
        }
        #[cfg(any(feature = "software-execution", test))]
        {
            if !self.projected {
                return self.check();
            }
            use core::mem::size_of;
            let record = size_of::<parallel::Frame>()
                + size_of::<parallel::ConcurrentPage>()
                + size_of::<(u64, usize)>();
            let bytes = frames
                .checked_mul(record)
                .and_then(|b| b.checked_add(slots.checked_mul(size_of::<Option<usize>>())?))
                .ok_or(MemoryError::Limit)?;
            if let Some(delta) = bytes.checked_sub(self.bytes).filter(|&d| d != 0) {
                let zone = self.domain.physical.as_ref().unwrap();
                zone.fork_views
                    .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                        n.checked_add(delta)
                    })
                    .map_err(|_| MemoryError::Limit)?;
                self.bytes = bytes;
            }
            self.check()
        }
    }
    pub(crate) fn check(&self) -> Result<(), MemoryError> {
        self.domain.check_growth(false)
    }
}

impl Memory {
    pub(crate) fn shares_physical_heap(&self) -> bool {
        self.owner
            .mm
            .account
            .total
            .as_ref()
            .and_then(|t| t.pressure.get())
            .is_some_and(|domain| domain.physical.is_some())
    }

    pub(crate) fn below_physical_low(&self) -> bool {
        self.owner
            .mm
            .account
            .total
            .as_ref()
            .and_then(|t| t.pressure.get())
            .is_some_and(|domain| {
                domain.physical.as_ref().is_some_and(|zone| {
                    let memory = domain.memory();
                    zone.available(memory.free) < MemoryPressure::watermarks_for(memory.total)[1]
                })
            })
    }

    pub fn hardware_mappings(&self) -> bool {
        if let Some(shared) = self.owner.shared() {
            return shared.borrow().hardware_mappings();
        }
        self.owner.providers.registered() && !self.owner.projected() && !self.owner.has_arena()
    }

    /// Task creation still has to install CPU state, the initial execution
    /// view and scheduler membership. Preserve the low-to-min reserve for
    /// already admitted tasks (including a parent's next stack COW fault).
    /// Check after the child resources are built, before publishing any PID.
    pub fn admit_task(&self) -> Result<(), MemoryError> {
        if let Some(shared) = self.owner.shared() {
            return shared.borrow().admit_task();
        }
        if let Some(domain) = self
            .owner
            .mm
            .account
            .total
            .as_ref()
            .and_then(|t| t.pressure.get())
        {
            domain.check_growth(true)?;
        }
        Ok(())
    }
}
impl MemoryPressure {
    /// A physical provider can acquire another hardware grant. Its reply
    /// never admits a task by itself. Recheck the live source, including
    /// fork reservations and pages consumed by competing tasks.
    pub fn bind_growth(&self, grow: Arc<dyn Fn(usize) -> bool + Send + Sync>) {
        if let Some(zone) = &self.physical {
            let _ = zone.grow.set(grow);
        }
    }
    fn check_growth(self: &Arc<Self>, publishing: bool) -> Result<(), MemoryError> {
        let Some(zone) = &self.physical else {
            return Ok(());
        };
        let info = self.memory();
        let [min, low, high] = Self::watermarks_for(info.total);
        let floor = if publishing { low } else { min };
        let pending = zone.fork_views.load(Ordering::Relaxed);
        if info.free.saturating_sub(pending) >= floor {
            return Ok(());
        }
        // No blocking writeback or mapping rendezvous under original-mm
        // custody. Clean cache reclaim can finish here. Resample actual
        // physical availability, including competing forks and old pins.
        if zone
            .active
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
        {
            let _pass = Pass(self.clone());
            zone.root
                .reclaim(high.saturating_add(pending).saturating_sub(info.free));
            let free = zone.available(self.memory().free);
            if free < floor {
                zone.extend(high.saturating_sub(free));
            }
        }
        if zone.available(self.memory().free) < floor {
            return Err(MemoryError::Limit);
        }
        Ok(())
    }
}
impl Drop for ForkView {
    fn drop(&mut self) {
        if self.bytes != 0 {
            let zone = self.domain.physical.as_ref().unwrap();
            zone.fork_views.fetch_sub(self.bytes, Ordering::Relaxed);
            if zone.waiting() {
                self.domain.source_changed();
            }
        }
    }
}

impl MemoryPressure {
    /// Hidden ancestor of memory controllers, independent of their limits.
    /// Root file cache pages participate even with no memory controller.
    pub fn physical_root(&self) -> Option<Arc<MemoryCgroup>> {
        self.physical.as_ref().map(|zone| zone.root.clone())
    }

    pub fn physical(source: PressureSource) -> Arc<Self> {
        Self::with_source(source, false, Some(Physical::new()))
    }
}

impl PressureTask {
    /// Called only for an actual physical first touch or copy. Sparse virtual
    /// reservations, existing aliases and residency-only counters bypass it.
    pub(crate) fn physical_page(
        self: &Arc<Self>,
        file: bool,
    ) -> Result<Option<Arc<MemoryCgroup>>, MemoryError> {
        let Some(zone) = self.admit_growth()? else {
            return Ok(None);
        };
        self.admitted();
        Ok(file.then(|| zone.root.clone()))
    }

    /// Provider descriptors and file accounting nodes share the physical
    /// heap. Check before deferring to the mm owner, while the faulting task
    /// can still wait. Only the actual touch completes page admission.
    pub(crate) fn admit_provider(self: &Arc<Self>) -> Result<(), MemoryError> {
        self.admit_growth().map(|_| ())
    }

    fn admit_growth(self: &Arc<Self>) -> Result<Option<&Physical>, MemoryError> {
        let Some(zone) = &self.domain.physical else {
            return Ok(None);
        };
        let memory = self.domain.memory();
        let [min, low, high] = MemoryPressure::watermarks_for(memory.total);
        let free = zone.available(memory.free);
        if free < low {
            self.direct_reclaim(zone, free, min, high)?;
        } else if zone.retry_below.load(Ordering::Relaxed) != usize::MAX {
            zone.retry_below.store(usize::MAX, Ordering::Relaxed);
        }
        Ok(Some(zone))
    }

    #[cold]
    fn direct_reclaim(
        self: &Arc<Self>,
        zone: &Physical,
        free: usize,
        min: usize,
        high: usize,
    ) -> Result<(), MemoryError> {
        let mut after = free;
        if free <= zone.retry_below.load(Ordering::Relaxed)
            && zone
                .active
                .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
        {
            let pass = Pass(self.domain.clone());
            if let Some(wait) = zone.root.pressure(high.saturating_sub(free)) {
                let resource = Arc::new(ReclaimWait {
                    wait,
                    pass: Slot::new(Some(pass)),
                });
                return Err(PageWait::resource(resource).fault(0));
            }
            after = zone.available(self.domain.memory().free);
            if after < min && zone.extend(high.saturating_sub(after)) {
                after = zone.available(self.domain.memory().free);
            }
            // No repeated full walk for every first touch on an unreclaimable
            // working set. Retry on further depletion or a new low crossing.
            let next = if after > min {
                min + (after - min) / 2
            } else {
                0
            };
            zone.retry_below.store(next, Ordering::Relaxed);
            drop(pass);
        }
        if after >= min || self.protected.load().is_some_and(|check| check()) {
            return Ok(());
        }
        // Preserve room for the original workers to finish I/O, unmap, and
        // exit. Use the existing bounded admission lifetime and wait protocol.
        let (deadline, generation) = self.begin_admission(Instant::now())?;
        zone.waiters.fetch_add(1, Ordering::Relaxed);
        Err(PageWait::resource(Arc::new(AllocationWait {
            domain: self.domain.clone(),
            bytes: min,
            deadline,
            generation,
            actor: self.clone(),
            scans: Vec::new(),
        }))
        .fault(0))
    }
}

struct Pass(Arc<MemoryPressure>);
impl Drop for Pass {
    fn drop(&mut self) {
        let zone = self.0.physical.as_ref().unwrap();
        zone.active.store(false, Ordering::Release);
        self.0.source_changed();
    }
}

struct ReclaimWait {
    wait: Arc<PageWait>,
    pass: Slot<Option<Pass>>,
}
impl ResourceWait for ReclaimWait {
    fn event_only(&self) -> bool {
        self.wait.event_only()
    }
    fn ready(&self) -> bool {
        if !self.wait.ready() {
            return false;
        }
        drop(self.pass.replace(None));
        true
    }
    fn subscribe(
        &self,
        signal: &Arc<trames_shared::IoSignal>,
    ) -> Vec<trames_shared::IoSubscription> {
        self.wait.subscribe(signal)
    }
    fn deadline(&self) -> Option<Instant> {
        self.wait.deadline()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CgroupMemoryKind as Kind, CgroupPageCharge as Charge, CgroupReservation};

    fn setup() -> (
        Arc<AtomicUsize>,
        Arc<MemoryPressure>,
        Arc<CgroupMemoryTarget>,
    ) {
        let free = Arc::new(AtomicUsize::new(128 << 20));
        let sample = free.clone();
        let domain = MemoryPressure::physical(Arc::new(move || PressureMemory {
            total: 128 << 20,
            free: sample.load(Ordering::Relaxed),
            available: 128 << 20,
        }));
        let actor = Arc::new(CgroupMemoryTarget::default());
        actor.bind_pressure(&domain);
        (free, domain, actor)
    }
    fn wait_for_page() -> Arc<PageWait> {
        let Err(MemoryError::Pending(fault)) = Charge::new(Kind::Anonymous) else {
            panic!("physical wait")
        };
        fault.wait
    }

    #[test]
    fn a_real_grant_must_arrive_before_admitting_the_original_task() {
        let (free, domain, _actor) = setup();
        free.store(0, Ordering::Relaxed);
        domain.bind_growth(Arc::new(|_| true));
        assert!(matches!(domain.check_growth(true), Err(MemoryError::Limit)));
        let (free, domain, _actor) = setup();
        free.store(0, Ordering::Relaxed);
        domain.bind_growth(Arc::new(move |bytes| {
            free.store(bytes, Ordering::Relaxed);
            true
        }));
        domain.check_growth(true).unwrap();
        assert!(domain.memory().free > 0);
    }

    fn parent_in(domain: &Arc<MemoryPressure>) -> Memory {
        let mut mm = Memory::default();
        mm.set_total_limit(128 << 20).unwrap();
        let total = mm.owner.mm.account.total.as_ref().unwrap();
        assert!(total.pressure.set(domain.clone()).is_ok());
        mm
    }

    #[test]
    fn physical_provider_waits_before_queueing_an_unserviceable_demand() {
        let (free, domain, actor) = setup();
        let mut mm = parent_in(&domain);
        let mut registry = parallel::Registry::default();
        let base = 1 << 30;
        mm.map_shared_anonymous(base, 4 << 20, Permissions::RW, false)
            .unwrap();
        let view = mm.parallel_view(&mut registry).unwrap();
        let _scope = actor.scope();
        let [min, _, high] = domain.watermarks();
        free.store(min - 1, Ordering::Relaxed);
        let address = base + 37;
        let Err(MemoryError::Pending(fault)) = view.read_array::<1>(address) else {
            panic!("expected physical wait")
        };
        assert_eq!(fault.address, address);
        assert!(fault.wait.deadline().is_some());
        assert!(!fault.wait.ready());
        assert!(!mm.memory_report().has_demands());
        free.store(high, Ordering::Relaxed);
        assert!(fault.wait.ready());
        drop(fault);
        let Err(MemoryError::Pending(next)) = view.read_array::<1>(address) else {
            panic!("expected provider demand")
        };
        drop(view);
        mm.publish_joined().unwrap();
        assert!(mm.activate_proc_reads());
        assert!(next.wait.ready());
        assert_eq!(mm.read_array::<1>(address).unwrap(), [0]);
    }

    #[test]
    fn physical_provider_clusters_follow_residency_in_both_directions() {
        let (free, domain, _) = setup();
        let mut mm = parent_in(&domain);
        // Eager slots belong only to an active software projection.
        let mut hardware = Memory::unprojected(1 << 24);
        for m in [&mut hardware, &mut mm, &mut Memory::default()] {
            for len in [
                mmu::DIRECT_MAPPING_BYTES,
                mmu::DIRECT_MAPPING_BYTES + PAGE_SIZE,
                4 << 20,
            ] {
                let base = 1 << 28;
                m.map_shared_anonymous(base, len, Permissions::RW, false)
                    .unwrap();
                let eager = m.owner.has_arena() && len <= mmu::DIRECT_MAPPING_BYTES;
                let slots = if eager { len / PAGE_SIZE } else { 0 };
                assert_eq!(m.owner.pages.len(), slots as usize);
                assert_eq!(m.owner.anonymous.overlaps(base, base + len), !eager);
                assert_eq!(m.resident_bytes(), 0);
                m.unmap(base, len).unwrap();
            }
        }

        let mut registry = parallel::Registry::default();
        let start = 1 << 30;
        let end = start + (4 << 20);
        mm.map_shared_anonymous(start, end - start, Permissions::RW, false)
            .unwrap();
        let demand = |mm: &mut Memory, registry: &mut parallel::Registry, base| {
            let view = mm.parallel_view(registry).unwrap();
            let Err(MemoryError::Pending(fault)) = view.read_array::<1>(base) else {
                panic!("expected a demand at {base:#x}")
            };
            drop(view);
            mm.publish_joined().unwrap();
            assert!(mm.activate_proc_reads());
            assert!(fault.wait.ready());
        };
        for (first, forward) in [(start, true), (end - PAGE_SIZE, false)] {
            let at = |i| {
                if forward {
                    first + i * PAGE_SIZE
                } else {
                    first - i * PAGE_SIZE
                }
            };
            let before = mm.owner.pages.len();
            demand(&mut mm, &mut registry, first);
            // Queued adjacent demands did not read a single page yet.
            demand(&mut mm, &mut registry, at(1u64));
            assert_eq!(mm.owner.pages.len(), before + 2);
            let mut view = mm.parallel_view(&mut registry).unwrap();
            view.write_array(first, [41]).unwrap();
            view.write_array(at(1u64), [42]).unwrap();
            drop(view);
            mm.publish_joined().unwrap();
            demand(&mut mm, &mut registry, at(2u64));
            assert_eq!(mm.owner.pages.len(), before + 5);
            let mut view = mm.parallel_view(&mut registry).unwrap();
            view.write_array(at(4u64), [43]).unwrap();
            drop(view);
            mm.publish_joined().unwrap();
            free.store(domain.watermarks()[1] - 1, Ordering::Relaxed);
            demand(&mut mm, &mut registry, at(5u64));
            assert_eq!(mm.owner.pages.len(), before + 6);
            free.store(128 << 20, Ordering::Relaxed);
            assert_eq!(mm.read_array::<1>(at(1u64)).unwrap(), [42]);
        }
        assert_eq!(mm.resident_bytes(), 6 * PAGE_SIZE as usize);
    }

    #[test]
    fn fork_rejects_partial_sparse_copy_without_pinning_the_failed_child() {
        let (free, domain, _) = setup();
        let mut mm = parent_in(&domain);
        let mut registry = parallel::Registry::default();
        let base = 0x40000;
        mm.map(base, PAGE_SIZE * 16384, Permissions::RW).unwrap();
        let mut view = mm.parallel_view(&mut registry).unwrap();
        for i in 0..512 {
            view.write_array(base + i * PAGE_SIZE, [(i % 251 + 1) as u8])
                .unwrap();
        }
        drop(view);
        mm.publish_joined().unwrap();
        assert_eq!(mm.read_array::<1>(base).unwrap(), [1]);
        let store = mm
            .owner
            .anonymous
            .containing(base)
            .unwrap()
            .1
            .template
            .store
            .clone();
        let descriptor = |address| store.lookup(address).unwrap().descriptor();
        let original = descriptor(base).unwrap();
        let count = || {
            (0..512u64)
                .filter(|i| descriptor(base + *i * PAGE_SIZE).is_some())
                .count()
        };
        let before = count();
        assert_eq!(before, 1);
        let epoch = mm.owner.fork_epoch.get();
        let total = mm.owner.mm.account.total.as_ref().unwrap();
        let rss = total.used.load(Ordering::Relaxed);
        let zone = domain.physical.as_ref().unwrap();
        let min = domain.watermarks()[0];
        free.store(
            min + core::mem::size_of::<parallel::Frame>() * 128,
            Ordering::Relaxed,
        );
        for _ in 0..3 {
            assert!(matches!(mm.try_fork_for(42), Err(MemoryError::Limit)));
            assert_eq!(count(), before);
            assert!(Arc::ptr_eq(&descriptor(base).unwrap(), &original));
            assert_eq!(total.used.load(Ordering::Relaxed), rss);
            assert_eq!(mm.owner.fork_epoch.get(), epoch);
            assert_eq!(zone.fork_views.load(Ordering::Relaxed), 0);
        }
        free.store(128 << 20, Ordering::Relaxed);
        let mut child = mm.try_fork_for(42).unwrap();
        child.write_array(base, [99]).unwrap();
        assert_eq!(mm.read_array::<1>(base).unwrap(), [1]);
        assert_eq!(child.read_array::<1>(base).unwrap(), [99]);
        drop(child);
        assert_eq!(zone.fork_views.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn failed_sparse_hardware_fork_rolls_back_actual_charges_without_future_frames() {
        let (free, domain, _) = setup();
        let mut mm = parent_in(&domain);
        mm.prepare_hardware().unwrap();
        let base = 1 << 32;
        let page = PAGE_SIZE as usize;
        mm.map(base, PAGE_SIZE * 512, Permissions::RW).unwrap();
        mm.memory_report().bind_read_waker(Arc::new(|_| {}));

        let mut view = mm.task_memory().unwrap();
        for i in 0..512 {
            view.write_array(base + i * PAGE_SIZE, [(i % 251 + 1) as u8])
                .unwrap();
        }
        drop(view);
        mm.publish_joined().unwrap();
        let total = mm.owner.mm.account.total.as_ref().unwrap();
        let zone = domain.physical.as_ref().unwrap();
        let epoch = mm.owner.fork_epoch.get();
        let store = mm
            .owner
            .anonymous
            .containing(base)
            .unwrap()
            .1
            .template
            .store
            .clone();
        let owners = || {
            (0..512)
                .filter(|i| !store.lookup(base + i * PAGE_SIZE).unwrap().private())
                .count()
        };
        assert_eq!(owners(), 0);
        for n in [0, 1, 256, 511] {
            total.limit.store((512 + n) * page, Ordering::Relaxed);
            assert!(matches!(mm.try_fork(), Err(MemoryError::Limit)));
            assert_eq!(total.used.load(Ordering::Relaxed), 512 * page);
            assert_eq!(owners(), 0);
            assert_eq!(mm.owner.fork_epoch.get(), epoch);
            assert_eq!(zone.fork_views.load(Ordering::Relaxed), 0);
        }
        total.limit.store(1024 * page, Ordering::Relaxed);
        free.store(domain.watermarks()[0], Ordering::Relaxed);
        let child = mm.try_fork().unwrap();
        assert!(child.owner.frames.is_empty() && child.owner.pages.is_empty());
        assert_eq!(owners(), 512);
        assert!(store.lookup(base).unwrap().descriptor().is_none());
        assert_eq!(zone.fork_views.load(Ordering::Relaxed), 0);
        assert_eq!(total.used.load(Ordering::Relaxed), 1024 * page);
        assert_eq!(child.read_array::<1>(base).unwrap(), [1]);
        drop(child);
        assert_eq!(total.used.load(Ordering::Relaxed), 512 * page);
        free.store(128 << 20, Ordering::Relaxed);
        let mut resumed = mm.task_memory().unwrap();
        resumed.write_array(base, [9]).unwrap();
        assert_eq!(resumed.read_array::<1>(base).unwrap(), [9]);
        assert!(mm.owner.pages.is_empty() && mm.owner.frames.is_empty());
    }

    #[test]
    fn pending_fork_views_compete_until_dispatch_or_cancellation_and_wake_faults() {
        let (free, domain, actor) = setup();
        let mut mm = parent_in(&domain);
        mm.map(0x10000, PAGE_SIZE, Permissions::RW).unwrap();
        mm.write_array(0x10000, [17]).unwrap();
        let mut child = mm.try_fork().unwrap();
        let zone = domain.physical.as_ref().unwrap();
        let held = zone.fork_views.load(Ordering::Relaxed);
        assert!(held > 0);
        let min = domain.watermarks()[0];
        free.store(min + held, Ordering::Relaxed);
        assert!(matches!(mm.try_fork(), Err(MemoryError::Limit)));
        assert_eq!(zone.fork_views.load(Ordering::Relaxed), held);
        free.store(min, Ordering::Relaxed);
        let _scope = actor.scope();
        let wait = wait_for_page();
        assert!(!wait.ready());
        let mut registry = parallel::Registry::default();
        let view = child.parallel_view(&mut registry).unwrap();
        assert!(wait.ready());
        assert_eq!(zone.fork_views.load(Ordering::Relaxed), 0);
        assert_eq!(view.read_array::<1>(0x10000).unwrap(), [17]);
        drop(view);
        free.store(min + held, Ordering::Relaxed);
        drop(mm.try_fork().unwrap());
        assert_eq!(zone.fork_views.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn failed_task_publication_refunds_the_first_view_and_allows_parent_cow() {
        let (free, domain, actor) = setup();
        let mut parent = parent_in(&domain);
        parent.map(0x10000, PAGE_SIZE, Permissions::RW).unwrap();
        parent.write_array(0x10000, [3]).unwrap();
        let zone = domain.physical.as_ref().unwrap();
        let [min, low, _] = domain.watermarks();
        let _scope = actor.scope();
        for _ in 0..3 {
            free.store(low, Ordering::Relaxed);
            let child = parent.try_fork_for(17).unwrap();
            let held = zone.fork_views.load(Ordering::Relaxed);
            assert!(held > 0 && held < low - min);
            assert!(matches!(child.admit_task(), Err(MemoryError::Limit)));
            drop(child);
            assert_eq!(zone.fork_views.load(Ordering::Relaxed), 0);
            parent.write_array(0x10000, [4]).unwrap();
            assert_eq!(parent.resident_bytes(), PAGE_SIZE as usize);
        }
        free.store(128 << 20, Ordering::Relaxed);
        let mut child = parent.try_fork_for(18).unwrap();
        child.admit_task().unwrap();
        let mut registry = parallel::Registry::default();
        let view = child.parallel_view(&mut registry).unwrap();
        assert_eq!(zone.fork_views.load(Ordering::Relaxed), 0);
        assert_eq!(view.read_array::<1>(0x10000).unwrap(), [4]);
    }
    #[test]
    fn fork_of_an_untouched_reservation_does_not_bill_virtual_pages() {
        let (free, domain, _) = setup();
        let mut mm = parent_in(&domain);
        mm.map(0x40000, 1 << 32, Permissions::RW).unwrap();
        free.store(domain.watermarks()[0], Ordering::Relaxed);
        let child = mm.try_fork().unwrap();
        assert_eq!(child.resident_bytes(), 0);
        assert_eq!(
            domain
                .physical
                .as_ref()
                .unwrap()
                .fork_views
                .load(Ordering::Relaxed),
            0
        );
    }

    #[test]
    fn reclaim_follows_last_physical_pin_across_wait_and_actor_migration() {
        let (_, domain, actor) = setup();
        let _scope = actor.scope();
        let owners = crate::MappedResidents::default();
        let pin = owners.cache_charge().unwrap();
        assert!(owners.mark_reclaimed());
        owners.invalidate_evicted_cache();
        assert_eq!(domain.reclaimed(), 0);
        actor.set(Some(MemoryCgroup::new(None)));
        drop(pin);
        assert_eq!(domain.reclaimed(), 1);
        assert_eq!(domain.scanned_pages(), 1);
        // Observing or polling another pass cannot recount that completion.
        domain.physical_root().unwrap().reclaim(PAGE_SIZE as usize);
        assert_eq!(domain.reclaimed(), 1);
        let hosted = MemoryPressure::with_source(Arc::new(PressureMemory::default), false, None);
        hosted.reclaimed_pages(3);
        assert_eq!((hosted.scanned_pages(), hosted.reclaimed()), (3, 3));
    }

    #[test]
    fn transient_free_page_does_not_restart_fault_deadline() {
        let (free, domain, actor) = setup();
        let _scope = actor.scope();
        let [min, _, _] = domain.watermarks();
        free.store(min - 1, Ordering::Relaxed);
        let wait = wait_for_page();
        let deadline = wait.deadline().unwrap();
        free.store(min, Ordering::Relaxed);
        assert!(wait.ready());
        drop(wait);
        free.store(min - 1, Ordering::Relaxed);
        let retry = wait_for_page();
        assert_eq!(retry.deadline(), Some(deadline));
        drop(retry);
        actor.finish_pressure_execution();
        assert_eq!(domain.state.inspect(|s| s.stalled), 0);
    }

    #[test]
    fn minimum_wait_retries_on_physical_release_without_a_psi_monitor() {
        let (free, domain, actor) = setup();
        let _scope = actor.scope();
        assert!(!domain.monitored());
        let [min, _, _] = domain.watermarks();
        free.store(min - 1, Ordering::Relaxed);
        let reservation = CgroupReservation::new(1 << 20, Kind::Shmem).unwrap();
        assert_eq!(reservation.pages(), 1 << 20);
        let wait = wait_for_page();
        assert!(wait.deadline().is_some());
        assert!(!wait.ready());
        let zone = domain.physical.as_ref().unwrap();
        assert!(zone.waiting());
        assert!(actor.take_oom().is_none());
        free.store(min, Ordering::Relaxed);
        domain.released();
        assert!(wait.ready());
        drop(wait);
        assert!(!zone.waiting());
        drop(Charge::new(Kind::Anonymous).unwrap());
        assert!(!actor
            .memory_pressure_task()
            .unwrap()
            .admitting
            .load(Ordering::Relaxed));
        free.store(0, Ordering::Relaxed);
        drop(wait_for_page());
        assert!(!zone.waiting());
        assert!(!actor
            .memory_pressure_task()
            .unwrap()
            .admitting
            .load(Ordering::Relaxed));
    }

    struct Held(Arc<PageWait>, AtomicUsize);
    impl CgroupReclaim for Held {
        fn reclaim(&self, _: &MemoryCgroup, _: usize) -> usize {
            0
        }
        fn writeback(&self, _: &Arc<MemoryCgroup>, _: usize) -> Option<Arc<PageWait>> {
            self.1.fetch_add(1, Ordering::Relaxed);
            Some(self.0.clone())
        }
    }

    #[test]
    fn physical_writeback_is_shared_and_cancellation_releases_the_scan() {
        let (free, domain, actor) = setup();
        let _scope = actor.scope();
        let charge = Charge::new(Kind::File).unwrap();
        let resource = Arc::new(Held(Arc::default(), AtomicUsize::new(0)));
        let erased: Arc<dyn CgroupReclaim> = resource.clone();
        charge.register_reclaimer(&erased);
        let [min, low, _] = domain.watermarks();
        free.store(low - 1, Ordering::Relaxed);
        let wait = wait_for_page();
        assert!(!wait.ready());
        let peer = Arc::new(CgroupMemoryTarget::default());
        peer.bind_pressure(&domain);
        {
            let _scope = peer.scope();
            drop(Charge::new(Kind::Anonymous).unwrap());
            assert_eq!(resource.1.load(Ordering::Relaxed), 1);
        }
        drop(wait);
        let wait = wait_for_page();
        assert_eq!(resource.1.load(Ordering::Relaxed), 2);
        resource.0.finish();
        assert!(wait.ready());
        free.store(min - 1, Ordering::Relaxed);
        let blocked = wait_for_page();
        assert!(
            !blocked.ready(),
            "completed writeback alone does not free memory"
        );
        drop(blocked);
    }

    #[test]
    fn exhausted_wait_returns_limit_and_preserves_protected_exit_progress() {
        let (free, _, actor) = setup();
        let _scope = actor.scope();
        let task = actor.memory_pressure_task().unwrap();
        free.store(0, Ordering::Relaxed);
        let (_, generation) = task
            .begin_admission(Instant::now() - Duration::from_secs(3))
            .unwrap();
        task.retry_admission(generation);
        task.release_admission(generation);
        assert!(matches!(
            Charge::new(Kind::Anonymous),
            Err(MemoryError::Limit)
        ));
        task.set_protected(Arc::new(|| true));
        drop(Charge::new(Kind::Anonymous).unwrap());
    }
}
