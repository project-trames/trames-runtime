// SPDX-License-Identifier: GPL-3.0-or-later
//! Stable identity and execution domain of the original address space.
//!
//! Memory owns the mapping policy and the only mutable reference at admission.
//! An active user pins the domain directly. A cached translation generation
//! cannot keep a hardware root alive or choose a backend for the next user.

use super::{Account, ExecutionState, Memory, MemoryError};
use crate::{new_backing_identity, HardwareMappingReset, HardwarePublication, PAGE_SIZE};
use alloc::{sync::Arc, vec::Vec};
use core::{
    any::Any,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
};
use trames_execution::memory::{
    changes::{merge_ranges, TableRefresh},
    revocation::HardwareHistory,
};

pub struct Mm {
    pub(super) identity: u64,
    // All current users observe the original residency and COW owner.
    // A detached report may still retain a previous accounting domain.
    pub(super) account: Arc<Account>,
    pub(super) ic_epoch: AtomicU64,
    // Private bytes are already canonical. A change in any actor survives
    // retirement of that actor and replacement of its translation caches.
    private_dirty: AtomicBool,
    pub(super) admission: Arc<trames_shared::access::Gate<false>>,
    pub(super) state: Option<Arc<dyn ExecutionState>>,
    // A replacement can race a retained service reader. Invalidate
    // its entire domain without mutating history under that reader.
    // Sample the accepted context once, never consult a worker's
    // current cgroup while comparing a CPU's installed translation.
    ranges_enabled: AtomicBool,
    domain: AtomicU64,
    generation: u64,
    membership: u64,
    history: HardwareHistory,
}

impl Mm {
    pub(super) fn new(identity: u64, account: Arc<Account>) -> Self {
        Self {
            identity,
            account,
            ic_epoch: AtomicU64::new(0),
            private_dirty: AtomicBool::new(false),
            admission: Arc::default(),
            state: None,
            ranges_enabled: AtomicBool::new(false),
            domain: AtomicU64::new(0),
            generation: 0,
            membership: 0,
            history: Default::default(),
        }
    }

    pub fn execution_state<T: Any + Send + Sync>(&self) -> Option<Arc<T>> {
        let state: Arc<dyn Any + Send + Sync> = self.state.as_ref()?.clone();
        state.downcast().ok()
    }

    pub fn uses_execution_state<T: Any + Send + Sync>(&self, state: &T) -> bool {
        self.state.as_deref().is_some_and(|current| {
            let current: &dyn Any = current;
            current
                .downcast_ref::<T>()
                .is_some_and(|domain| core::ptr::eq(domain, state))
        })
    }

    /// One dirty indication covers all canonical private pages of this mm.
    /// Byte accesses retain their own ordering. The existing actor handoff
    /// orders publication, and readers need not take ownership of a hot line.
    #[inline]
    pub fn mark_private_writes(&self) {
        if !self.private_writes_pending() {
            self.private_dirty.store(true, Ordering::Relaxed);
        }
    }
    #[inline]
    pub(super) fn private_writes_pending(&self) -> bool {
        self.private_dirty.load(Ordering::Relaxed)
    }
    pub(super) fn invalidate_instructions(&self) {
        self.ic_epoch.fetch_add(1, Ordering::Release);
        if let Some(state) = &self.state {
            state.invalidate_instructions();
        }
    }
}

impl Memory {
    pub(super) fn publish_private_writes(&mut self) {
        if self.mm.private_writes_pending() && self.mm.private_dirty.swap(false, Ordering::Relaxed)
        {
            self.revision = self.revision.wrapping_add(1);
        }
    }
    pub fn execution_state<T: Any + Send + Sync>(&self) -> Option<Arc<T>> {
        if let Some(shared) = &self.shared {
            return shared.borrow().execution_state();
        }
        self.mm.execution_state()
    }

    /// CLONE_VM must perform both lookup and creation under the same custody.
    /// Reusing an installed backend is valid with running peers. Changing one
    /// requires a joined mm, including service users from older generations.
    pub fn get_or_init_execution_state<T: ExecutionState>(
        &mut self,
        init: impl FnOnce() -> Result<Arc<T>, MemoryError>,
    ) -> Result<Arc<T>, MemoryError> {
        if let Some(shared) = &self.shared {
            return shared.borrow_mut().get_or_init_execution_state(init);
        }
        if let Some(state) = self.mm.execution_state() {
            return Ok(state);
        }
        if self.has_parallel_users() || Arc::get_mut(&mut self.mm).is_none() {
            return Err(MemoryError::BackingIo(95));
        }
        // Complete the previous backend's writes before replacing its root.
        // Failure preserves the owner and any still-journaled work.
        self.flush_before_edit()?;
        let state = init()?;
        // No new user can enter through this exclusive Memory.
        Arc::get_mut(&mut self.mm).expect("joined mm").state = Some(state.clone());
        self.parallel_cache = None;
        self.reset_active_mappings(self.mm.account.native_allowed());
        Ok(state)
    }
}

impl Mm {
    #[inline]
    pub fn hardware_ranges_enabled(&self) -> bool {
        self.ranges_enabled.load(Ordering::Relaxed)
    }
    fn translation_domain(&self) -> u64 {
        self.domain.load(Ordering::Relaxed)
    }
    #[inline]
    fn mapping_version(&self) -> u64 {
        self.generation.max(self.translation_domain())
    }
    /// Hardware translations depend only on mapping and COW identity.
    #[inline]
    pub fn hardware_generation(&self) -> u64 {
        self.mapping_version().max(self.account.cow_epoch())
    }
    /// The second component changes only when explicit slot membership
    /// changes. A batch of edits advances it once, regardless of page count.
    #[inline]
    pub fn hardware_publication(&self) -> HardwarePublication {
        HardwarePublication((self.translation_domain(), self.membership))
    }
    #[inline]
    pub fn hardware_publication_matches(&self, token: &HardwarePublication) -> bool {
        *token == self.hardware_publication()
    }
    pub(super) fn tracking_mappings(&self) -> bool {
        self.translation_domain() != 0
    }
    pub(super) fn start_mapping_domain(&self) {
        if !self.tracking_mappings() {
            self.ranges_enabled
                .store(self.account.native_allowed(), Ordering::Relaxed);
            self.domain.store(new_backing_identity(), Ordering::Relaxed);
        }
    }
    pub(super) fn reset_mappings(mm: &mut Arc<Mm>, enabled: bool) {
        if let Some(current) = Arc::get_mut(mm) {
            current.history = Default::default();
            current.generation = 0;
            current.membership = 0;
        }
        mm.ranges_enabled.store(enabled, Ordering::Relaxed);
        mm.domain.store(new_backing_identity(), Ordering::Relaxed);
    }
    /// Only the original mm publishes edits. Live page-table modifications
    /// use the separate admission and remote acknowledgement protocol.
    /// A retained reader forbids an incremental update of its history.
    pub(super) fn publish_mappings(
        mm: &mut Arc<Mm>,
        addresses: impl Iterator<Item = u64>,
        mut ranges: Vec<core::ops::Range<u64>>,
    ) {
        if !mm.tracking_mappings() {
            return;
        }
        let mut membership = false;
        for address in addresses {
            membership = true;
            if let Some(last) = ranges.last_mut().filter(|r| r.end == address) {
                last.end += PAGE_SIZE;
            } else {
                ranges.push(address..address + PAGE_SIZE);
            }
        }
        if ranges.is_empty() {
            return;
        }
        let Some(owner) = Arc::get_mut(mm) else {
            let enabled = mm.hardware_ranges_enabled();
            Self::reset_mappings(mm, enabled);
            return;
        };
        merge_ranges(&mut ranges);
        let before = owner.hardware_generation();
        owner.generation = new_backing_identity();
        if membership {
            owner.membership = owner.generation;
        }
        if let Some(state) = &owner.state {
            state.note_joined_mappings(owner.generation, &ranges);
        }
        owner.history.record(before, ranges);
    }
    #[cfg(test)]
    pub(super) fn recorded_ranges(&self) -> usize {
        self.history.range_count()
    }
    /// Deltas after a previously observed mapping token. None means history
    /// expired or the domain changed: revalidate the cached mappings.
    pub fn hardware_mapping_changes(&self, since: u64) -> Option<impl Iterator<Item = u64> + '_> {
        Some(
            self.hardware_mapping_ranges(since)?
                .flat_map(|range| range.step_by(PAGE_SIZE as usize)),
        )
    }
    /// Bounded interval journal for hardware backends. Intersect with cached
    /// mappings rather than enumerating untouched pages in a large changed VMA.
    /// Intervals from different updates can overlap or arrive out of order.
    pub fn hardware_mapping_ranges(
        &self,
        since: u64,
    ) -> Option<impl Iterator<Item = core::ops::Range<u64>> + Clone + '_> {
        self.hardware_mapping_delta(since).ok()
    }
    /// Joined backends reconcile PTEs and writable tokens against one union.
    /// Root slots stay stable across vector compaction. A replaced publication
    /// domain, lost history or COW needs full revalidation of both indexes.
    pub fn hardware_sync_ranges(
        &self,
        since: u64,
        publication_domain: u64,
    ) -> Option<Vec<core::ops::Range<u64>>> {
        self.joined_ranges(since, publication_domain).ok()
    }

    fn joined_ranges(
        &self,
        since: u64,
        publication_domain: u64,
    ) -> Result<Vec<core::ops::Range<u64>>, HardwareMappingReset> {
        if since == u64::MAX || publication_domain != self.translation_domain() {
            return Err(HardwareMappingReset::Domain);
        }
        let mut ranges: Vec<_> = self.hardware_mapping_delta(since)?.collect();
        merge_ranges(&mut ranges);
        Ok(ranges)
    }

    /// Only the installed execution state receives joined edits. A replaced
    /// root, a different observer, COW or a change of block eligibility
    /// cannot rely on that table's local edit history.
    pub fn hardware_table_refresh<T: crate::ExecutionState>(
        &self,
        owner: &T,
        since: u64,
        publication_domain: u64,
        ranges_enabled: bool,
    ) -> TableRefresh {
        if ranges_enabled != self.hardware_ranges_enabled() || !self.uses_execution_state(owner) {
            return TableRefresh::All;
        }
        match self.joined_ranges(since, publication_domain) {
            Ok(ranges) => TableRefresh::Ranges(ranges),
            Err(HardwareMappingReset::HistoryExpired | HardwareMappingReset::OversizedChange)
                if since < self.mapping_version() =>
            {
                TableRefresh::Expired { since }
            }
            Err(_) => TableRefresh::All,
        }
    }
    /// Same journal lookup with a reason for full revalidation. Backends can
    /// attribute an existing fallback without another scan or guest query.
    pub fn hardware_mapping_delta(
        &self,
        since: u64,
    ) -> Result<impl Iterator<Item = core::ops::Range<u64>> + Clone + '_, HardwareMappingReset>
    {
        // A replacement may occur while a service reader retains the old
        // history. Its generation can never validate a newer domain.
        if since < self.translation_domain() {
            return Err(HardwareMappingReset::Domain);
        }
        self.history
            .delta(since, self.mapping_version(), self.account.cow_epoch())
    }
}

impl Memory {
    // Standalone hardware consumers have no projection to refresh. Drain
    // the original VMA edits at the same joined preparation boundary.
    pub(super) fn prepare_mappings(&mut self) {
        self.mm.start_mapping_domain();
        if self.parallel_cache.is_none() {
            if self.mapping_retirements_pending() {
                self.reclaim_unused();
            }
            let slots = core::mem::take(&mut self.parallel_mappings);
            let ranges = core::mem::take(&mut self.parallel_anonymous_changes);
            Mm::publish_mappings(&mut self.mm, slots.into_iter(), ranges);
        }
    }
    pub(super) fn mapping_retirements_pending(&self) -> bool {
        !self.anonymous_retired.is_empty()
            || self.has_backings
                && self.private_invalidation_revision
                    != crate::backing::private_invalidation_revision()
    }
    pub(super) fn reset_active_mappings(&mut self, enabled: bool) {
        if self.mm.tracking_mappings() {
            Mm::reset_mappings(&mut self.mm, enabled);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{cpu_memory::CpuMemory, Permissions};
    use core::ops::Range;
    #[derive(Default)]
    struct Installed(std::sync::Mutex<(u64, Vec<Range<u64>>)>);
    impl ExecutionState for Installed {
        fn invalidate_instructions(&self) {}
        fn note_joined_mappings(&self, generation: u64, edits: &[Range<u64>]) {
            let mut records = self.0.lock().unwrap();
            assert!(generation > records.0);
            *records = (generation, edits.to_vec());
        }
    }
    fn expect(memory: &mut Memory, installed: &Installed, expected: &[Range<u64>]) {
        let since = memory.mm.hardware_generation();
        let domain = memory.mm.hardware_publication().identity().0;
        memory.prepare_hardware().unwrap();
        let now = memory.mm.hardware_generation();
        let ranges = memory.mm.hardware_sync_ranges(since, domain).unwrap();
        assert_eq!(ranges, expected);
        if !expected.is_empty() {
            assert!(now > since);
            assert_eq!(*installed.0.lock().unwrap(), (now, ranges));
        } else {
            assert_eq!(now, since);
        }
        assert!(memory.parallel_cache.is_none());
        assert!(memory.mmu.is_none());
        assert!(memory.parallel_anonymous_changes.is_empty());
        assert!(memory.parallel_mappings.is_empty());
    }

    #[test]
    fn unprojected_sparse_and_explicit_changes_reach_installed_hardware() {
        let mut m = Memory::unprojected(1 << 24);
        let installed = m
            .get_or_init_execution_state(|| Ok(Arc::new(Installed::default())))
            .unwrap();
        m.prepare_hardware().unwrap();
        let base = 1 << 33;
        let len = 1 << 30;
        let end = base + len;
        let dst = 1 << 36;
        let p = PAGE_SIZE;
        let low = p * 2;
        let sparse_token = m.mm.hardware_publication();
        m.map(base, len, Permissions::RW).unwrap();
        assert_eq!(m.resident_bytes(), 0);
        assert!(m.pages.is_empty());
        expect(&mut m, &installed, core::slice::from_ref(&(base..end)));
        assert!(m.mm.hardware_publication_matches(&sparse_token));
        m.map_shared_anonymous(low, p, Permissions::RW, false)
            .unwrap();
        assert_eq!(m.pages.len(), 1);
        expect(&mut m, &installed, core::slice::from_ref(&(low..low + p)));
        assert!(!m.mm.hardware_publication_matches(&sparse_token));
        let with_file = m.mm.hardware_publication();
        assert!(m.protect(end, p, Permissions::R).is_err());
        expect(&mut m, &installed, &[]);
        m.protect(base, p, Permissions::R).unwrap();
        m.protect(base + p, p, Permissions::R).unwrap();
        m.discard(end - p, p).unwrap();
        m.unmap(low, p).unwrap();
        expect(
            &mut m,
            &installed,
            &[low..low + p, base..base + p * 2, end - p..end],
        );
        assert!(!m.mm.hardware_publication_matches(&with_file));
        m.remap(base, p, dst, p, false).unwrap();
        expect(&mut m, &installed, &[base..base + p, dst..dst + p]);
        m.unmap(dst, p).unwrap();
        m.unmap(base + p, len - p).unwrap();
        expect(&mut m, &installed, &[base + p..end, dst..dst + p]);
        expect(&mut m, &installed, &[]);
        assert_eq!(m.resident_bytes(), 0);
        assert!(m.anonymous_retired.is_empty());
    }

    #[test]
    fn losing_staged_slots_on_provider_failure_revokes_the_old_root() {
        struct Serial;
        impl crate::PageBacking for Serial {
            fn check(&self, _: u64) -> Result<(), MemoryError> {
                Ok(())
            }
            fn read(&self, _: usize, out: &mut [u8]) -> Result<(), MemoryError> {
                out.fill(17);
                Ok(())
            }
            fn write(&self, _: usize, _: &[u8]) -> Result<(), MemoryError> {
                Err(MemoryError::InvalidRange)
            }
            fn sync(&self) -> Result<(), MemoryError> {
                Ok(())
            }
            fn version(&self) -> u64 {
                1
            }
            fn writable(&self) -> bool {
                false
            }
            fn next_page(&self, _: u64) -> Result<Arc<dyn crate::PageBacking>, MemoryError> {
                Err(MemoryError::InvalidRange)
            }
        }
        let mut m = Memory::unprojected(1 << 24);
        let mut registry = crate::parallel::Registry::default();
        registry.use_hardware();
        m.map_shared_anonymous(PAGE_SIZE, PAGE_SIZE, Permissions::RW, false)
            .unwrap();
        m.prepare_hardware().unwrap();
        let view = m.parallel_view(&mut registry).unwrap();
        let old = view.mm().hardware_generation();
        let grants = view.mm().hardware_publication();
        drop(view);
        m.map_backed(
            PAGE_SIZE,
            alloc::vec![Arc::new(Serial)],
            false,
            Permissions::R,
            true,
        )
        .unwrap();
        assert!(m.parallel_view(&mut registry).is_none());
        assert!(m.parallel_cache.is_none());
        m.prepare_hardware().unwrap();
        assert!(!m.mm.hardware_publication_matches(&grants));
        assert!(m.mm.hardware_mapping_delta(old).is_err());
        assert_eq!(m.read_u64(PAGE_SIZE).unwrap(), u64::from_ne_bytes([17; 8]));
        m.unmap(PAGE_SIZE, PAGE_SIZE).unwrap();
        m.map(PAGE_SIZE, PAGE_SIZE, Permissions::R).unwrap();
        assert_eq!(
            m.parallel_view(&mut registry)
                .unwrap()
                .read_array::<1>(PAGE_SIZE)
                .unwrap(),
            [0]
        );
    }

    #[test]
    fn retained_service_prevents_rewriting_history_but_cannot_validate_a_stale_grant() {
        let mut m = Memory::unprojected(1 << 24);
        let installed = m
            .get_or_init_execution_state(|| Ok(Arc::new(Installed::default())))
            .unwrap();
        m.prepare_hardware().unwrap();
        m.map(PAGE_SIZE, PAGE_SIZE, Permissions::RW).unwrap();
        expect(
            &mut m,
            &installed,
            core::slice::from_ref(&(PAGE_SIZE..PAGE_SIZE * 2)),
        );
        let reader = m.mm.clone();
        let first = reader.hardware_generation();
        let grants = reader.hardware_publication();
        let n = reader.recorded_ranges();
        m.unmap(PAGE_SIZE, PAGE_SIZE).unwrap();
        m.prepare_hardware().unwrap();
        assert!(Arc::ptr_eq(&m.mm, &reader));
        assert_eq!(reader.recorded_ranges(), n);
        assert!(!reader.hardware_publication_matches(&grants));
        assert!(matches!(
            reader.hardware_mapping_delta(first),
            Err(HardwareMappingReset::Domain)
        ));
        let now = reader.hardware_generation();
        drop(reader);
        m.map(PAGE_SIZE, PAGE_SIZE, Permissions::R).unwrap();
        expect(
            &mut m,
            &installed,
            core::slice::from_ref(&(PAGE_SIZE..PAGE_SIZE * 2)),
        );
        assert!(m.mm.hardware_mapping_delta(first).is_err());
        assert_eq!(
            m.mm.hardware_mapping_changes(now)
                .unwrap()
                .collect::<Vec<_>>(),
            [PAGE_SIZE]
        );
    }
    #[test]
    fn unprojected_hardware_authority_survives_fork_budget_and_shared_handle() {
        let mut m = Memory::unprojected(1 << 24);
        let base = PAGE_SIZE;
        m.map(base, PAGE_SIZE, Permissions::RW).unwrap();
        m.write(base, &[31]).unwrap();
        m.prepare_hardware().unwrap();
        let old = m.mm.hardware_generation();
        let mut child = m.try_fork().unwrap();
        assert!(matches!(
            m.mm.hardware_mapping_delta(old),
            Err(HardwareMappingReset::Cow)
        ));
        child.prepare_hardware().unwrap();
        assert_ne!(child.mm.hardware_publication(), m.mm.hardware_publication());
        let confirmed = m.mm.hardware_generation();
        m.protect(base, PAGE_SIZE, Permissions::R).unwrap();
        m.prepare_hardware().unwrap();
        assert_eq!(
            m.mm.hardware_mapping_changes(confirmed)
                .unwrap()
                .collect::<Vec<_>>(),
            [base]
        );
        m.protect(base, PAGE_SIZE, Permissions::RW).unwrap();
        m.prepare_hardware().unwrap();
        let domain = m.mm.hardware_publication();
        assert_eq!(m.set_limit(0), Err(MemoryError::Limit));
        assert!(m.mm.hardware_publication_matches(&domain));
        m.set_limit(crate::ADDRESS_LIMIT as usize).unwrap();
        m.prepare_hardware().unwrap();
        assert!(m.mm.hardware_ranges_enabled());
        assert!(!m.mm.hardware_publication_matches(&domain));
        m.set_cgroup_controlled(true).unwrap();
        m.prepare_hardware().unwrap();
        assert!(!m.mm.hardware_ranges_enabled());
        assert!(!child.mm.hardware_ranges_enabled());
        let before = m.mm.hardware_generation();
        let mut thread = m.share();
        thread.protect(base, PAGE_SIZE, Permissions::R).unwrap();
        m.prepare_hardware().unwrap();
        let mm = m.shared.as_ref().unwrap().borrow();
        assert!(mm.mm.hardware_generation() > before);
        assert!(mm.parallel_cache.is_none());
        assert!(mm.mmu.is_none());
    }
}
