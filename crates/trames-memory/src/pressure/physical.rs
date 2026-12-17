// SPDX-License-Identifier: GPL-3.0-or-later
//! Direct reclaim for a resident kernel sharing a finite physical allocator
//! with user pages. No per-process quota is inferred from a physical grant.
use super::*;
use trames_shared::ResourceWait;

pub(super) struct Physical {
    root: Arc<MemoryCgroup>,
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
        let Some(zone) = &self.domain.physical else {
            return Ok(None);
        };
        let memory = self.domain.memory();
        let [min, low, high] = MemoryPressure::watermarks_for(memory.total);
        if memory.free < low {
            self.direct_reclaim(zone, memory.free, min, high)?;
        } else if zone.retry_below.load(Ordering::Relaxed) != usize::MAX {
            zone.retry_below.store(usize::MAX, Ordering::Relaxed);
        }
        self.admitted();
        Ok(file.then(|| zone.root.clone()))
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
            after = self.domain.memory().free;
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
