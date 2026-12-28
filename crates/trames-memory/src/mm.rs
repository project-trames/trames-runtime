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

/// One short read of the installed hardware root. The permit is local
/// to the installing CPU and cannot survive a scheduling point. Page
/// faults still acquire their own storage and backing references.
#[must_use]
pub struct RootRead<'a> {
    mm: &'a Mm,
    permit: trames_shared::access::Reader<'a, false>,
}
impl RootRead<'_> {
    pub fn mm(&self) -> &Mm {
        self.mm
    }
    pub(super) fn try_exclusive<R>(&self, run: impl FnOnce() -> R) -> Option<R> {
        self.permit.try_exclusive(run)
    }
    /// Keep only the admission identity for the joined root assertion.
    #[cfg(target_os = "none")]
    pub fn admission(&self) -> Arc<trames_shared::access::Gate<false>> {
        self.mm.admission.clone()
    }
    /// Prevent new installers across every generation of this mm. The
    /// backend separately withdraws any users of the previous translation.
    #[cfg(target_os = "none")]
    pub fn replace_root<R>(&self, replace: impl FnOnce() -> R) -> Result<R, Arc<crate::PageWait>> {
        self.try_exclusive(replace)
            .ok_or_else(|| crate::PageWait::resource(self.mm.admission.drain()))
    }
}

pub struct Mm {
    pub(super) identity: u64,
    // All current users observe the original residency and COW owner.
    // A detached report may still retain a previous accounting domain.
    pub(super) account: Arc<Account>,
    // The same live residency policy applies to every task and MS_INVALIDATE
    // observer. A fork starts with no locks, even while the parent runs.
    pub(super) locks: crate::locking::Locks,
    pub(super) region_layout: Arc<crate::anonymous::Layout>,
    // A single read root names the current sparse VMAs, guard intervals
    // and original materialized page slots. Retired software readers may
    // retain an earlier root but cannot publish it back into the mm.
    pub(super) mappings: trames_shared::state::Slot<Option<Arc<crate::anonymous::Mappings>>>,
    // Installed by the first observer or cold demand of this image. A closed
    // empty slot prevents a late service borrower from creating a new lifetime.
    pub(super) report: trames_shared::Published<Option<crate::MemoryReport>>,
    // Only the first successful registration under exclusive mm custody
    // installs this registry. A descriptor probe needs no fault service.
    pub(super) userfaults: Option<Arc<crate::userfault::Faults>>,
    pub(super) ic_epoch: Arc<AtomicU64>,
    // File writes should invalidate only mms which admitted executable
    // aliases. IC maintenance separately invalidates all page byte proofs.
    pub(super) file_code_epoch: Arc<AtomicU64>,
    pub(super) layout_publication:
        trames_shared::state::Slot<Option<Arc<crate::layout::Publication>>>,
    pub(super) provider_domains: crate::providers::Domains,
    pub(super) file_mappings: crate::providers::FileMappings,
    pub(super) file_writes: Arc<crate::writeback::FileWrites>,
    // Private bytes are already canonical. A change in any actor survives
    // retirement of that actor and replacement of its translation caches.
    private_dirty: AtomicBool,
    // Original slots belong to the mm. Only its structural owner replaces
    // the journal at a join. The gate protects just the pointer exchange.
    pub(super) writes:
        trames_shared::state::Slot<Option<Arc<trames_execution::memory::dirty::DirtyPages>>>,
    // A retained mapping can still address an older provider. Keep this
    // conservative capability with the mm, never with individual actors.
    async_providers: AtomicBool,
    pub(super) admission: Arc<trames_shared::access::Gate<false>>,
    pub(super) state: Option<Arc<dyn ExecutionState>>,
    // A replacement can race a retained service reader. Invalidate
    // its entire domain without mutating history under that reader.
    // Sample the accepted context once, never consult a worker's
    // current cgroup while comparing a CPU's installed translation.
    ranges_enabled: AtomicBool,
    domain: AtomicU64,
    generation: u64,
    membership: AtomicU64,
    history: HardwareHistory,
    // File notifications and commit dependencies coalesce by mapping.
    // Ordinary RAM and fixed shared storage require no provider entries.
}

impl Mm {
    pub(super) fn new(
        identity: u64,
        account: Arc<Account>,
        region_layout: Arc<crate::anonymous::Layout>,
        async_providers: bool,
    ) -> Self {
        Self {
            identity,
            account,
            region_layout,
            mappings: Default::default(),
            report: Default::default(),
            userfaults: Default::default(),
            locks: Default::default(),
            ic_epoch: Arc::default(),
            file_code_epoch: Arc::default(),
            layout_publication: Default::default(),
            provider_domains: Default::default(),
            file_mappings: Default::default(),
            file_writes: Default::default(),
            private_dirty: AtomicBool::new(false),
            writes: Default::default(),
            async_providers: AtomicBool::new(async_providers),
            admission: Arc::default(),
            state: None,
            ranges_enabled: AtomicBool::new(false),
            domain: AtomicU64::new(0),
            generation: 0,
            membership: AtomicU64::new(0),
            history: Default::default(),
        }
    }

    pub(super) fn note_async_provider(&self) {
        self.async_providers.store(true, Ordering::Relaxed);
    }

    #[inline]
    pub(super) fn has_async_providers(&self) -> bool {
        self.async_providers.load(Ordering::Relaxed)
    }

    #[inline]
    pub(super) fn userfault_range(&self, start: u64, end: u64) -> bool {
        self.userfaults
            .as_ref()
            .is_some_and(|f| f.intersects(start, end))
    }
    #[inline]
    pub(super) fn userfaults_active(&self) -> bool {
        self.userfaults
            .as_ref()
            .is_some_and(|faults| faults.active())
    }

    #[inline]
    pub(super) fn async_faults_possible(&self) -> bool {
        self.account.copy_may_wait() || self.has_async_providers()
    }

    /// The caller must finish installing or revalidating the root and
    /// register as a user before giving up this permit. On contention
    /// the caller parks outside this stack and retries the entire install.
    #[inline]
    pub fn read_root(&self) -> Result<RootRead<'_>, Arc<crate::PageWait>> {
        Ok(RootRead {
            mm: self,
            permit: self
                .admission
                .install()
                .map_err(crate::PageWait::resource)?,
        })
    }
    /// Hosted installation at a boundary allowed to wait. Keep the
    /// permit through PTE publication, then release before TLB waits.
    #[cfg(not(target_os = "none"))]
    pub fn hosted_root(&self) -> RootRead<'_> {
        RootRead {
            mm: self,
            permit: self.admission.read(),
        }
    }
    /// End installation before entering a peer invalidation barrier.
    #[cfg(not(target_os = "none"))]
    pub fn with_hosted_root<R>(&self, install: impl FnOnce(&RootRead<'_>) -> R) -> R {
        install(&self.hosted_root())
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
        if self.owner.mm.private_writes_pending()
            && self.owner.mm.private_dirty.swap(false, Ordering::Relaxed)
        {
            self.owner.revision = self.owner.revision.wrapping_add(1);
        }
    }
    /// Inspect the real owner even if this task holds a CLONE_VM handle.
    /// The callback cannot return a borrow into the coordinator body.
    pub fn with_mm<R>(&self, inspect: impl FnOnce(&Mm) -> R) -> R {
        if let Some(shared) = self.owner.shared() {
            return shared.borrow().with_mm(inspect);
        }
        inspect(&self.owner.mm)
    }
    pub fn execution_state<T: Any + Send + Sync>(&self) -> Option<Arc<T>> {
        self.with_mm(Mm::execution_state)
    }

    /// CLONE_VM must perform both lookup and creation under the same custody.
    /// Reusing an installed backend is valid with running peers. Changing one
    /// requires a joined mm, including service users from older generations.
    pub fn get_or_init_execution_state<T: ExecutionState>(
        &mut self,
        init: impl FnOnce() -> Result<Arc<T>, MemoryError>,
    ) -> Result<Arc<T>, MemoryError> {
        if let Some(shared) = self.owner.shared() {
            return shared.borrow_mut().get_or_init_execution_state(init);
        }
        if let Some(state) = self.owner.mm.execution_state() {
            return Ok(state);
        }
        if self.has_accessors() || Arc::get_mut(&mut self.owner.mm).is_none() {
            return Err(MemoryError::BackingIo(95));
        }
        // Complete the previous backend's writes before replacing its root.
        // Failure preserves the owner and any still-journaled work.
        self.flush_before_edit()?;
        let state = init()?;
        // No new user can enter through this exclusive Memory.
        Arc::get_mut(&mut self.owner.mm).expect("joined mm").state = Some(state.clone());
        self.owner.discard_projection();
        self.reset_active_mappings(self.owner.mm.account.native_allowed());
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
    // A software projection can be rebuilt with the original writable
    // bindings still in use. Its translation domain is not a grant lifetime.
    #[inline]
    pub(crate) fn write_generation(&self) -> u64 {
        self.membership.load(Ordering::Relaxed)
    }
    /// The second component changes only when explicit slot membership
    /// changes. A batch of edits advances it once, regardless of page count.
    #[inline]
    pub fn hardware_publication(&self) -> HardwarePublication {
        HardwarePublication((self.translation_domain(), self.write_generation()))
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
            let id = new_backing_identity();
            self.membership.store(id, Ordering::Relaxed);
            self.domain.store(id, Ordering::Relaxed);
        }
    }
    pub(super) fn reset_mappings(mm: &mut Arc<Mm>, enabled: bool) {
        Self::reset_root(mm, enabled, false);
    }
    pub(super) fn reset_root(mm: &mut Arc<Mm>, enabled: bool, retained: bool) {
        if let Some(current) = Arc::get_mut(mm) {
            current.history = Default::default();
            current.generation = 0;
        }
        let id = new_backing_identity();
        if !retained || mm.write_generation() == 0 {
            mm.membership.store(id, Ordering::Relaxed);
        }
        mm.ranges_enabled.store(enabled, Ordering::Relaxed);
        mm.domain.store(id, Ordering::Relaxed);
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
            owner.membership.store(owner.generation, Ordering::Relaxed);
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

impl crate::providers::Providers {
    fn attach_slot(
        &mut self,
        changes: &mut crate::providers::DomainChanges,
        base: u64,
        page: &mut crate::Page,
    ) {
        self.update(changes, base, Some(page));
        if let Some(backing) = &page.backing {
            if backing.shared || !backing.private_current() {
                return;
            }
        }
        // A real fork retains its immutable original until a write. The
        // last unique owner can transfer the allocation without copying.
        let unique = Arc::strong_count(&page.bytes) == 1;
        let joined = page.permissions.write && page.charge.write_ready();
        if (page.bytes.shared().is_none() && (unique || !page.charge.retains_contents()))
            || (joined && !unique)
        {
            page.physical_bytes(false, |bytes, _| crate::SharedPage::from_owned(bytes));
        }
    }
}

impl Memory {
    // A software executor consumes the edit log itself. Retire the
    // registrations and their dependency counts under the same mm custody.
    #[cfg(any(feature = "software-execution", test))]
    pub(super) fn retire_hardware_providers(&mut self) {
        self.owner.providers = Default::default();
        self.owner
            .mm
            .provider_domains
            .edit(|domains| domains.clear());
    }

    // The first attachment covers ELF and stack pages written before the
    // translation domain existed. Later joins consume just the edited slots.
    pub(super) fn prepare_mappings(&mut self) {
        // A mapping reader is withdrawn for mprotect, discard and munmap.
        // Only the affected explicit slots enter edits. Reconstructing every
        // provider here would make each anonymous edit scale with mapped files.
        let cold = !self.owner.providers.registered();
        self.owner.mm.start_mapping_domain();
        if self.mapping_retirements_pending() {
            self.reclaim_unused();
        }
        let original = &mut *self.owner;
        original.withdraw_file_changes();
        let mut edits = core::mem::take(&mut original.edits);
        let edited = !edits.explicit.is_empty();
        {
            let providers = &mut original.providers;
            let mut changes = crate::providers::DomainChanges::default();
            if cold {
                for (&base, &slot) in &original.pages {
                    providers.attach_slot(
                        &mut changes,
                        base,
                        original.frames[slot].as_mut().unwrap(),
                    );
                }
            } else {
                for &base in &edits.explicit {
                    if let Some(&slot) = original.pages.get(&base) {
                        providers.attach_slot(
                            &mut changes,
                            base,
                            original.frames[slot].as_mut().unwrap(),
                        );
                    } else {
                        providers.update(&mut changes, base, None);
                    }
                }
                {
                    let mut replaced = alloc::collections::BTreeSet::new();
                    providers.changes(
                        |base| {
                            original.frames[original.pages[&base]]
                                .as_ref()
                                .expect("live file mapping")
                        },
                        &mut replaced,
                        &mut edits.ranges,
                    );
                    for base in replaced {
                        providers.update(
                            &mut changes,
                            base,
                            original.frames[original.pages[&base]].as_ref(),
                        );
                        edits.explicit.insert(base);
                    }
                }
            }
            changes.publish(&original.mm);
            providers.finish_registration();
        }
        Mm::publish_mappings(&mut original.mm, edits.explicit.into_iter(), edits.ranges);
        if let Some(root) = original.live_mappings().filter(|_| !edited && !cold) {
            original.frames.expose(root.slots.as_ref());
        } else {
            original.observe_mappings(Some(original.mm.ic_epoch.clone()), true);
        }
    }
    pub(super) fn mapping_retirements_pending(&self) -> bool {
        !self.owner.anonymous_retired.is_empty()
            || self.owner.mm.file_mappings.changed()
            || self.owner.has_backings
                && self.owner.private_invalidation_revision
                    != crate::backing::private_invalidation_revision()
    }
    pub(super) fn reset_active_mappings(&mut self, enabled: bool) {
        if self.owner.mm.tracking_mappings() {
            Mm::reset_mappings(&mut self.owner.mm, enabled);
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
        let since = memory.owner.mm.hardware_generation();
        let domain = memory.owner.mm.hardware_publication().identity().0;
        memory.prepare_hardware().unwrap();
        let now = memory.owner.mm.hardware_generation();
        let ranges = memory.owner.mm.hardware_sync_ranges(since, domain).unwrap();
        assert_eq!(ranges, expected);
        if !expected.is_empty() {
            assert!(now > since);
            assert_eq!(*installed.0.lock().unwrap(), (now, ranges));
        } else {
            assert_eq!(now, since);
        }
        assert!(memory.owner.software_cache.is_none());
        assert!(memory.owner.mmu.is_none());
        assert!(memory.owner.edits.ranges.is_empty());
        assert!(memory.owner.edits.explicit.is_empty());
    }

    #[test]
    fn joined_cow_withdraws_the_parent_leaves_once_even_after_repeated_fork() {
        for (offset, pages) in [(8, 1), (PAGE_SIZE - 1, 2)] {
            let mut parent = Memory::unprojected(1 << 24);
            let installed = parent
                .get_or_init_execution_state(|| Ok(Arc::new(Installed::default())))
                .unwrap();
            let base = 0x10000;
            parent.map(base, 3 * PAGE_SIZE, Permissions::RW).unwrap();
            let at = base + offset;
            parent.write_array(at, [1, 1]).unwrap();
            parent.prepare_hardware().unwrap();
            for n in 1..=2u8 {
                let child = parent.try_fork().unwrap();
                parent.prepare_hardware().unwrap();
                parent.write_array(at, [n + 1, n + 1]).unwrap();
                expect(
                    &mut parent,
                    &installed,
                    core::slice::from_ref(&(base..base + pages * PAGE_SIZE)),
                );
                assert_eq!(child.read_array::<2>(at).unwrap(), [n, n]);
                assert_eq!(parent.read_array::<2>(at).unwrap(), [n + 1, n + 1]);
                parent.write(at, &[n + 1, n + 1]).unwrap();
                expect(&mut parent, &installed, &[]);
            }
        }
    }
    #[test]
    fn root_read_excludes_edits_without_an_execution_cache() {
        let mut m = Memory::unprojected(1 << 24);
        m.prepare_hardware().unwrap();
        let mm = &m.owner.mm;
        let old = mm.hardware_publication();
        let first = mm.read_root().ok().unwrap();
        assert!(first.mm().hardware_publication_matches(&old));
        let other = mm.read_root().ok().unwrap();
        assert!(mm.admission.try_write().is_none());
        drop(first);
        assert!(mm.admission.try_write().is_none());
        drop(other);
        let writer = mm.admission.try_write().unwrap();
        assert!(mm.read_root().is_err());
        drop(writer);
        assert!(mm.read_root().is_ok());
        assert!(m.owner.software_cache.is_none() && m.owner.mmu.is_none());
        assert!(m.owner.task_users.get().is_none());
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
        let sparse_token = m.owner.mm.hardware_publication();
        m.map(base, len, Permissions::RW).unwrap();
        assert_eq!(m.resident_bytes(), 0);
        assert!(m.owner.pages.is_empty());
        expect(&mut m, &installed, core::slice::from_ref(&(base..end)));
        assert!(m.owner.mm.hardware_publication_matches(&sparse_token));
        // Shared anonymous mappings now stay sparse even for one page.
        // Explicit fixed storage must still invalidate the slot publication.
        m.map_backed(
            low,
            crate::SharedAnonymousPages::fixed_mapping(1),
            true,
            Permissions::RW,
            false,
        )
        .unwrap();
        assert_eq!(m.owner.pages.len(), 1);
        expect(&mut m, &installed, core::slice::from_ref(&(low..low + p)));
        assert!(!m.owner.mm.hardware_publication_matches(&sparse_token));
        let with_file = m.owner.mm.hardware_publication();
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
        assert!(!m.owner.mm.hardware_publication_matches(&with_file));
        m.remap(base, p, dst, p, false).unwrap();
        expect(&mut m, &installed, &[base..base + p, dst..dst + p]);
        m.unmap(dst, p).unwrap();
        m.unmap(base + p, len - p).unwrap();
        expect(&mut m, &installed, &[base + p..end, dst..dst + p]);
        expect(&mut m, &installed, &[]);
        assert_eq!(m.resident_bytes(), 0);
        assert!(m.owner.anonymous_retired.is_empty());
    }

    #[test]
    fn joined_copyout_restores_explicit_slots_without_a_provider_poll() {
        let mut m = Memory::unprojected(1 << 24);
        let p = PAGE_SIZE;
        m.map(p, p * 2, Permissions::RW).unwrap();
        m.write_array(p, [1u8; 4]).unwrap();
        m.write_array(2 * p, [2u8; 4]).unwrap();
        m.prepare_hardware().unwrap();
        let root = m.owner.mm.mappings.load().unwrap();
        let token = m.owner.mm.hardware_publication();
        assert!(!m.owner.providers.needs_refresh());
        for value in [3, 4] {
            // A joined copyout such as CLONE_PARENT_SETTID takes exclusive
            // slot custody, but doesn't edit either mapping.
            m.write_array(p, [value; 4]).unwrap();
            let task = m.task_memory().unwrap();
            assert!(Arc::ptr_eq(&root, &task.mm().mappings.load().unwrap()));
            assert!(task.mm().hardware_publication_matches(&token));
            assert_eq!(task.read_array::<4>(p), Ok([value; 4]));
            assert_eq!(task.read_array::<4>(2 * p), Ok([2; 4]));
        }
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
        registry.use_fastmem();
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
        assert!(m.owner.software_cache.is_none());
        m.prepare_hardware().unwrap();
        assert!(!m.owner.mm.hardware_publication_matches(&grants));
        assert!(m.owner.mm.hardware_mapping_delta(old).is_err());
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
        let reader = m.owner.mm.clone();
        let first = reader.hardware_generation();
        let grants = reader.hardware_publication();
        let n = reader.recorded_ranges();
        m.unmap(PAGE_SIZE, PAGE_SIZE).unwrap();
        m.prepare_hardware().unwrap();
        assert!(Arc::ptr_eq(&m.owner.mm, &reader));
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
        assert!(m.owner.mm.hardware_mapping_delta(first).is_err());
        assert_eq!(
            m.owner
                .mm
                .hardware_mapping_changes(now)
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
        let old = m.owner.mm.hardware_generation();
        let mut child = m.try_fork().unwrap();
        assert!(matches!(
            m.owner.mm.hardware_mapping_delta(old),
            Err(HardwareMappingReset::Cow)
        ));
        child.prepare_hardware().unwrap();
        assert_ne!(
            child.owner.mm.hardware_publication(),
            m.owner.mm.hardware_publication()
        );
        let confirmed = m.owner.mm.hardware_generation();
        m.protect(base, PAGE_SIZE, Permissions::R).unwrap();
        m.prepare_hardware().unwrap();
        assert_eq!(
            m.owner
                .mm
                .hardware_mapping_changes(confirmed)
                .unwrap()
                .collect::<Vec<_>>(),
            [base]
        );
        m.protect(base, PAGE_SIZE, Permissions::RW).unwrap();
        m.prepare_hardware().unwrap();
        let domain = m.owner.mm.hardware_publication();
        assert_eq!(m.set_limit(0), Err(MemoryError::Limit));
        assert!(m.owner.mm.hardware_publication_matches(&domain));
        m.set_limit(crate::ADDRESS_LIMIT as usize).unwrap();
        m.prepare_hardware().unwrap();
        assert!(m.owner.mm.hardware_ranges_enabled());
        assert!(!m.owner.mm.hardware_publication_matches(&domain));
        m.set_cgroup_controlled(true).unwrap();
        m.prepare_hardware().unwrap();
        assert!(!m.owner.mm.hardware_ranges_enabled());
        assert!(!child.owner.mm.hardware_ranges_enabled());
        let before = m.owner.mm.hardware_generation();
        let mut thread = m.share();
        thread.protect(base, PAGE_SIZE, Permissions::R).unwrap();
        m.prepare_hardware().unwrap();
        let mm = m.owner.shared().unwrap().borrow();
        assert!(mm.owner.mm.hardware_generation() > before);
        assert!(mm.owner.software_cache.is_none());
        assert!(mm.owner.mmu.is_none());
    }
}
