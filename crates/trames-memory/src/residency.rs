// SPDX-License-Identifier: GPL-3.0-or-later
//! Demand accounting for guest pages, independent of virtual mapping size.
//! Anonymous software zeros pay on write; file bytes and physical hardware
//! exports pay on access. Worker frames retain the same per-page charge.
use super::*;
use crate::charge_cell::Cell;
use alloc::sync::Arc;
use core::{sync::atomic::AtomicBool, sync::atomic::AtomicU64, sync::atomic::AtomicUsize};
use trames_execution::memory::residency::{Admission, AtomicResidency, Residency};

pub(super) struct Budget {
    pub(super) used: AtomicUsize,
    pub(super) limit: AtomicUsize,
    pub(super) pressure: trames_shared::Published<Arc<MemoryPressure>>,
}

impl Budget {
    fn new(limit: usize) -> Arc<Self> {
        Arc::new(Self {
            pressure: Default::default(),
            used: AtomicUsize::new(0),
            limit: AtomicUsize::new(limit),
        })
    }
    fn take(&self, bytes: usize) -> Result<(), MemoryError> {
        if let Some(pressure) = self.pressure.get() {
            pressure.allocation(bytes)?;
        }
        self.used
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                used.checked_add(bytes)
                    .filter(|&n| n <= self.limit.load(Ordering::Relaxed))
            })
            .map(|_| ())
            .map_err(|_| MemoryError::Limit)
    }
}
#[derive(Clone, Default)]
struct Reclaimers {
    report: Option<alloc::sync::Weak<dyn crate::CgroupReclaim>>,
    groups: Vec<alloc::sync::Weak<crate::MemoryCgroup>>,
}
#[derive(Default)]
struct NativeRanges {
    usage: crate::cgroup_memory::NativeUsage,
    // Extents still owned by this mm's anonymous stores. Query indexes may
    // retain dead entries or transferred pages, so their capacity is not this
    // lifetime count. Only admission/retirement changes these relaxed hints.
    live_bytes: AtomicUsize,
    changed_bytes: AtomicUsize,
}
const NATIVE_PEAK_SAMPLE_BYTES: usize = 64 * 1024 * 1024;
pub(super) struct Account {
    local: Arc<Budget>,
    peak: AtomicUsize,
    pub(super) total: Option<Arc<Budget>>,
    native: trames_shared::Published<NativeRanges>,
    cow_epoch: AtomicU64,
    cgroup_controlled: AtomicBool,
    userfault_controlled: AtomicBool,
    reclaimer: trames_shared::state::Catalog<Reclaimers>,
    reclaim_identity: u64,
    reclaim_epoch: AtomicU64,
    pub(super) targets: crate::cgroup_memory::reclaim::Targets,
}
impl Account {
    // Guest region ownership and first-touch accounting can both return a
    // PageWait, even for an ordinary read of a resident, fork-shared page.
    // Select a resumable user copy before the syscall has any effects.
    // Hosted acquires these same resources synchronously.
    #[inline]
    pub(super) fn copy_may_wait(&self) -> bool {
        // Closing the last uffd wakes accepted copies. Until this image
        // ends those operations can still own a prefix they must not replay.
        cfg!(target_os = "none")
            || self.userfault_controlled.load(Ordering::Relaxed)
            || self.pressure_possible()
            || crate::CgroupMemoryTarget::active()
    }

    // HostManaged has no extra allocation admission. Its native pager already
    // retains its own waits; a PSI monitor alone must not stage every syscall.
    pub(super) fn can_prefault(&self, bytes: usize) -> bool {
        self.available() >= bytes
            && self
                .total
                .as_ref()
                .and_then(|b| b.pressure.get())
                .is_none_or(|pressure| pressure.can_prefault(bytes))
    }
    pub(super) fn pressure_possible(&self) -> bool {
        self.total
            .as_ref()
            .and_then(|total| total.pressure.get())
            .is_some_and(|pressure| pressure.allocation_waits_possible())
    }

    pub(super) fn reclaim_generation(&self) -> (u64, u64) {
        (
            self.reclaim_identity,
            self.reclaim_epoch.load(Ordering::Acquire),
        )
    }
    pub(super) fn bind_reclaimer(&self, report: &Arc<crate::report::Report>) {
        let resource: Arc<dyn crate::CgroupReclaim> = report.clone();
        let groups = self.reclaimer.edit(|index| {
            index.report = Some(Arc::downgrade(&resource));
            index.groups.retain(|group| group.strong_count() != 0);
            index.groups.clone()
        });
        if let Some(pressure) = self.total.as_ref().and_then(|total| total.pressure.get()) {
            pressure.register_report(&MemoryReport(report.clone()));
        }
        for group in groups.iter().filter_map(alloc::sync::Weak::upgrade) {
            group.register_reclaimer(&resource);
        }
    }
    fn track_reclaimer(&self, physical: &crate::cgroup_memory::PhysicalCharge) {
        let Some(group) = physical.owner() else {
            return;
        };
        let report = self.reclaimer.edit(|index| {
            index.groups.retain(|group| group.strong_count() != 0);
            let weak = Arc::downgrade(&group);
            if !index.groups.iter().any(|old| old.ptr_eq(&weak)) {
                index.groups.push(weak);
            }
            index.report.clone()
        });
        if let Some(resource) = report.as_ref().and_then(alloc::sync::Weak::upgrade) {
            physical.register_reclaimer(&resource);
        }
    }
    pub(super) fn cow_epoch(&self) -> u64 {
        self.cow_epoch.load(Ordering::Relaxed)
    }
    pub(super) fn publish_cow(&self) {
        self.cow_epoch
            .store(new_backing_identity(), Ordering::Relaxed);
    }
    pub(super) fn resident_bytes(&self) -> usize {
        self.local
            .used
            .load(Ordering::Relaxed)
            .saturating_add(self.native_resident())
    }
    pub(super) fn record_peak(&self, bytes: usize) -> usize {
        let peak = self.peak.load(Ordering::Relaxed);
        if bytes > peak {
            self.peak.fetch_max(bytes, Ordering::Relaxed).max(bytes)
        } else {
            peak
        }
    }
    pub(super) fn peak_bytes(&self) -> usize {
        let ordinary = self.local.used.load(Ordering::Relaxed);
        let peak = self.peak.load(Ordering::Relaxed);
        let native = self.native.get().and_then(|native| {
            native.changed_bytes.store(0, Ordering::Relaxed);
            native
                .usage
                .resident_bytes_above(peak.saturating_sub(ordinary))
        });
        self.record_peak(ordinary.saturating_add(native.unwrap_or(0)))
    }
    /// Return whether this retirement batch should sample historical RSS.
    /// Callers sample at most once per batch, before releasing its ranges.
    /// Unobserved store destruction only updates these lifetime hints. Current
    /// usage and quota queries continue using the original native usage index.
    pub(super) fn note_native_retire(&self, bytes: usize) -> bool {
        if bytes == 0 {
            return false;
        }
        let native = self.native.get().expect("registered native extent");
        let live = native.live_bytes.fetch_sub(bytes, Ordering::Relaxed) - bytes;
        let changed = native.changed_bytes.fetch_add(bytes, Ordering::Relaxed) + bytes;
        // A fixed stride still scans O(N²) survivors during a large sparse
        // teardown. Charge each full scan against at least its live capacity:
        // shrinking workloads sample geometrically, steady churn amortizes the
        // scan over comparable admission/retirement work. Historical RSS is an
        // accepted approximation; current and bounded usage stay unchanged.
        live == 0 || changed >= NATIVE_PEAK_SAMPLE_BYTES.max(live)
    }
    pub(super) fn block_allowed(&self) -> bool {
        !CgroupMemoryTarget::active()
            && !self.cgroup_controlled.load(Ordering::Relaxed)
            && !self.userfault_controlled.load(Ordering::Relaxed)
    }
    pub(super) fn native_allowed(&self) -> bool {
        self.native_under(self.local.limit.load(Ordering::Relaxed), None, None)
    }
    fn native_under(&self, limit: usize, cgroup: Option<bool>, userfault: Option<bool>) -> bool {
        !CgroupMemoryTarget::active()
            && !cgroup.unwrap_or_else(|| self.cgroup_controlled.load(Ordering::Relaxed))
            && !userfault.unwrap_or_else(|| self.userfault_controlled.load(Ordering::Relaxed))
            && limit >= ADDRESS_LIMIT as usize
            && self
                .total
                .as_ref()
                .is_none_or(|b| b.limit.load(Ordering::Relaxed) >= ADDRESS_LIMIT as usize)
    }
    // Moving all or part of an extent retains the physical registration.
    // Only balance the index lifetime hint consumed by prune and Store::drop.
    pub(super) fn retain_native_index(&self, len: usize) {
        self.native
            .get()
            .expect("registered native extent")
            .live_bytes
            .fetch_add(len, Ordering::Relaxed);
    }
    pub(super) fn register_native(
        &self,
        range: &Arc<dyn crate::HardwareRange>,
    ) -> Arc<crate::cgroup_memory::NativeCharge> {
        let charge = crate::cgroup_memory::NativeCharge::new(range);
        let native = self.native.get_or_publish(Default::default);
        native.live_bytes.fetch_add(range.len(), Ordering::Relaxed);
        native
            .changed_bytes
            .fetch_add(range.len(), Ordering::Relaxed);
        native.usage.register(&charge, range.len());
        charge
    }
    fn has_native(&self) -> bool {
        self.native
            .get()
            .is_some_and(|native| native.usage.has_live())
    }
    fn native_resident(&self) -> usize {
        self.native
            .get()
            .map_or(0, |native| native.usage.resident_bytes())
    }
    pub(super) fn available(&self) -> usize {
        let local = self
            .local
            .limit
            .load(Ordering::Relaxed)
            .saturating_sub(self.local.used.load(Ordering::Relaxed));
        self.total.as_ref().map_or(local, |total| {
            local.min(
                total
                    .limit
                    .load(Ordering::Relaxed)
                    .saturating_sub(total.used.load(Ordering::Relaxed)),
            )
        })
    }

    pub(super) fn new(limit: usize) -> Arc<Self> {
        Self::domain(limit, None, false, false)
    }
    fn domain(
        limit: usize,
        total: Option<Arc<Budget>>,
        cgroup: bool,
        userfault: bool,
    ) -> Arc<Self> {
        Arc::new(Self {
            peak: AtomicUsize::new(0),
            local: Budget::new(limit),
            total,
            native: Default::default(),
            cow_epoch: AtomicU64::new(0),
            userfault_controlled: AtomicBool::new(userfault),
            cgroup_controlled: AtomicBool::new(cgroup),
            reclaimer: Default::default(),
            reclaim_identity: crate::new_backing_identity(),
            reclaim_epoch: AtomicU64::new(0),
            targets: Default::default(),
        })
    }
    fn fork(&self) -> Arc<Self> {
        Self::domain(
            self.local.limit.load(Ordering::Relaxed),
            self.total.clone(),
            self.cgroup_controlled.load(Ordering::Relaxed),
            false,
        )
    }
    pub(super) fn take(&self, bytes: usize) -> Result<(), MemoryError> {
        self.local.take(bytes)?;
        if let Some(total) = &self.total {
            if let Err(error) = total.take(bytes) {
                self.local.used.fetch_sub(bytes, Ordering::Relaxed);
                return Err(error);
            }
        }
        Ok(())
    }
    pub(super) fn release(&self, bytes: usize) {
        self.refund(bytes);
        self.notify_release();
    }
    // Keep the atomic refund in the same short edit as withdrawing RSS.
    // The pressure callback must run after that edit.
    fn refund(&self, bytes: usize) {
        // The count immediately before a release captures the charged high-water
        // mark without changing first-touch or already-resident guest accesses.
        let before = self.local.used.fetch_sub(bytes, Ordering::Relaxed);
        self.record_peak(before);
        if let Some(total) = &self.total {
            total.used.fetch_sub(bytes, Ordering::Relaxed);
        }
    }
    fn notify_release(&self) {
        if let Some(pressure) = self.total.as_ref().and_then(|total| total.pressure.get()) {
            pressure.released();
        }
    }
}
// Unobserved pages in one contiguous allocation share a single reservation.
// Only a committed shard edit can transfer bytes into an ordinary page.
// Snapshots pin the ticket, but never duplicate its budget.
pub(super) struct BlockTicket {
    account: Arc<Account>,
    remaining: AtomicUsize,
}
impl BlockTicket {
    pub(super) fn reserve(account: &Arc<Account>, len: usize) -> Option<Arc<Self>> {
        if account.available() < len {
            return None;
        }
        account.take(len).ok()?;
        crate::fork::try_arc(Self {
            account: account.clone(),
            remaining: AtomicUsize::new(len),
        })
        .ok()
    }
    pub(super) fn transfer(&self, charge: &Charge) {
        debug_assert!(Arc::ptr_eq(&self.account, &charge.account));
        self.take(PAGE_SIZE as usize);
        charge.state.store(Residency::RESIDENT);
    }
    fn take(&self, len: usize) {
        let before = self.remaining.fetch_sub(len, Ordering::Relaxed);
        debug_assert!(before >= len);
    }
    pub(super) fn release(&self, len: usize) {
        self.take(len);
        self.account.release(len);
    }
}
impl Drop for BlockTicket {
    fn drop(&mut self) {
        let remaining = *self.remaining.get_mut();
        if remaining != 0 {
            self.account.release(remaining);
        }
    }
}
// A tentative RSS ticket is returned on failed physical admission, a
// superseding layout change, or an interrupted preparation.
struct Ticket<'a>(&'a Account);
impl<'a> Ticket<'a> {
    fn reserve(account: &'a Account) -> Result<Self, MemoryError> {
        account.take(PAGE_SIZE as usize)?;
        Ok(Self(account))
    }
    fn commit(self) {
        core::mem::forget(self)
    }
}
impl Drop for Ticket<'_> {
    fn drop(&mut self) {
        self.0.release(PAGE_SIZE as usize);
    }
}
pub(super) struct Charge {
    account: Arc<Account>,
    state: AtomicResidency,
    ownership: Cell<Ownership>,
    major: AtomicBool,
    // Only an exceptional write needs a retained buffer in ownership.
    // The kind is published before marking the root slot and reset only
    // at a full join. Ordinary shared pages never enter the quota guard.
    write: core::sync::atomic::AtomicU8,
}
#[derive(Clone, Default)]
struct Ownership {
    // An indirect writer or COW fault temporarily owns bytes which cannot
    // yet be reached through the backing. Never inherited by another mm.
    written: Option<Arc<crate::SharedPage>>,
    physical: Option<Arc<crate::cgroup_memory::PhysicalCharge>>,
    link: Link,
}

// An extent, a page-cache alias, and a detached private page awaiting
// COW are mutually exclusive. Keep their identity here without growing the
// per-page record. The unjoined writer pins its actual bytes separately.
pub(super) type Resolution = trames_shared::Published<Arc<crate::SharedPage>>;
type CacheLink = (Arc<crate::cgroup_memory::SharedCharge>, u64);
#[derive(Clone, Default)]
enum Link {
    #[default]
    None,
    Native(Arc<crate::cgroup_memory::NativeCharge>, usize),
    Fork(Arc<Resolution>),
    // An immutable fork origin cannot become a writable SharedPage. Keep
    // its actual read-only export only for this exact original allocation.
    Frozen(alloc::sync::Weak<PageBytes>, Arc<SharedPage>),
    // Virtual addresses are aligned. Preserve MAP_PRIVATE in the low bit.
    Cache(CacheLink),
}
impl Link {
    fn fork(&self) -> Option<Arc<Resolution>> {
        if let Self::Fork(page) = self {
            Some(page.clone())
        } else {
            None
        }
    }
    fn take_fork(&mut self) -> Self {
        if matches!(self, Self::Fork(_) | Self::Frozen(..)) {
            core::mem::take(self)
        } else {
            Self::None
        }
    }
    fn cache(&self) -> Option<&CacheLink> {
        match self {
            Self::Cache(link) => Some(link),
            _ => None,
        }
    }
    fn native(&self) -> (Arc<crate::cgroup_memory::NativeCharge>, usize) {
        let Self::Native(owner, offset) = self else {
            unreachable!("native charge must retain its extent")
        };
        (owner.clone(), *offset)
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(super) enum WriteSource {
    // 0 is the original page, with no extra reference.
    Deferred = 1,
    Copy = 2,
    Split = 3,
}

impl Charge {
    pub(super) fn hold_write(&self, bytes: &Arc<crate::SharedPage>, source: WriteSource) {
        if self.write.load(Ordering::Relaxed) != 0 {
            return;
        }
        self.ownership.edit(|o| {
            let current = o.written.get_or_insert_with(|| bytes.clone());
            debug_assert!(Arc::ptr_eq(current, bytes));
            self.write.store(source as u8, Ordering::Relaxed);
        });
    }
    #[inline]
    pub(super) fn written(&self) -> Option<(WriteSource, Arc<crate::SharedPage>)> {
        if self.write.load(Ordering::Relaxed) == 0 {
            return None;
        }
        self.ownership.read(|o| {
            let bytes = o.written.as_ref()?;
            let kind = match self.write.load(Ordering::Relaxed) {
                1 => WriteSource::Deferred,
                2 => WriteSource::Copy,
                3 => WriteSource::Split,
                _ => unreachable!("write source is live"),
            };
            Some((kind, bytes.clone()))
        })
    }
    pub(super) fn release_write(&self) {
        drop(self.ownership.edit(|o| {
            self.write.store(0, Ordering::Relaxed);
            (o.written.take(), o.link.take_fork())
        }));
    }
    // Paying for COW and publishing the new writable owner are separate.
    // A paid, unresolved fault must not bypass an outstanding joined wait.
    pub(super) fn awaiting_fork(&self) -> bool {
        // FORK_SHARED alone describes who must pay. A retained writer
        // may already have isolated the child's physical bytes at fork.
        self.ownership
            .read(|o| matches!(&o.link, Link::Fork(decision) if decision.get().is_none()))
    }
    pub(super) fn frozen_page(&self, origin: &Arc<PageBytes>) -> Option<Arc<SharedPage>> {
        self.ownership.read(|owner| match &owner.link {
            Link::Frozen(bytes, page) if bytes.as_ptr() == Arc::as_ptr(origin) => {
                Some(page.clone())
            }
            _ => None,
        })
    }
    // No allocator, provider or hardware destructor may run under the
    // ownership lock. Losing proposals are released after publication.
    pub(super) fn publish_frozen(
        &self,
        origin: &Arc<PageBytes>,
        candidate: Arc<SharedPage>,
    ) -> Result<Arc<SharedPage>, MemoryError> {
        let (winner, retired) = self.ownership.edit(|owner| {
            // The first write may have completed while this reader was
            // allocating a read-only export of the previous origin.
            if let Some(page) = &owner.written {
                return Ok((page.clone(), Link::None));
            }
            match &owner.link {
                Link::Frozen(bytes, page) if bytes.as_ptr() == Arc::as_ptr(origin) => {
                    return Ok((page.clone(), Link::None));
                }
                Link::None | Link::Frozen(..) => {}
                _ => return Err(MemoryError::InvalidRange),
            }
            let next = Link::Frozen(Arc::downgrade(origin), candidate.clone());
            Ok((candidate.clone(), core::mem::replace(&mut owner.link, next)))
        })?;
        drop(retired);
        Ok(winner)
    }
    // Publish the first private allocation directly on the original charge.
    // A read-only export wins until its exact translation is withdrawn.
    pub(super) fn split_origin(
        &self,
        previous: Option<&Arc<SharedPage>>,
        candidate: Arc<SharedPage>,
    ) -> Option<Arc<SharedPage>> {
        let (winner, old) = self.ownership.edit(|owner| {
            if let Some(bytes) = &owner.written {
                return (Some(bytes.clone()), Link::None);
            }
            match (&owner.link, previous) {
                (Link::None, None) => (),
                (Link::Frozen(_, old), Some(authorized)) if Arc::ptr_eq(old, authorized) => (),
                _ => return (None, Link::None),
            }
            let old = owner.link.take_fork();
            owner.written = Some(candidate.clone());
            self.write
                .store(WriteSource::Split as u8, Ordering::Relaxed);
            (Some(candidate.clone()), old)
        });
        drop(old);
        winner
    }

    #[cfg(not(target_os = "none"))]
    pub(super) fn exported_origin(&self, page: &Arc<SharedPage>) -> bool {
        self.ownership
            .read(|owner| matches!(&owner.link, Link::Frozen(_, bytes) if Arc::ptr_eq(bytes, page)))
    }

    pub(super) fn finish_joined_fork(&self) {
        drop(self.ownership.edit(|o| o.link.take_fork()));
    }
    // The charge belongs to exactly one mapping. Its readers (including
    // a software translation) must all see the same first private store.
    pub(super) fn fork_storage(&self) -> Result<Arc<Resolution>, MemoryError> {
        if let Some(owner) = self.ownership.read(|o| o.link.fork()) {
            return Ok(owner);
        }
        let candidate = crate::fork::try_arc(Resolution::new())?;
        self.ownership.edit(|o| {
            if matches!(o.link, Link::None) {
                o.link = Link::Fork(candidate.clone());
            }
            o.link.fork().ok_or(MemoryError::InvalidRange)
        })
    }

    pub(super) fn fresh(&self) -> Arc<Self> {
        Self::new(&self.account)
    }
    pub(super) fn retire_mapping(&self) {
        let released = self.ownership.edit(|_| {
            let rss = self.state.load().owns_rss();
            self.state.store(Residency::RETIRED);
            if rss {
                self.account.refund(PAGE_SIZE as usize);
            }
            rss
        });
        if released {
            self.account.notify_release();
        }
        // Keep the physical lease on this old object until its last actual
        // snapshot/byte owner dies. RSS admission belongs to the replacement PTE.
    }
    pub(super) fn new(account: &Arc<Account>) -> Arc<Self> {
        Self::try_new(account).expect("page charge exhausted")
    }
    pub(super) fn try_new(account: &Arc<Account>) -> Result<Arc<Self>, MemoryError> {
        crate::fork::try_arc(Self {
            account: account.clone(),
            state: AtomicResidency::new(Residency::ABSENT),
            ownership: Default::default(),
            major: AtomicBool::new(false),
            write: Default::default(),
        })
    }
    /// A fresh fork charge has no concurrent consumers until task publication.
    /// Reserve against the actual shared budgets, then publish its final state;
    /// the first-touch state machine is only needed by already shared charges.
    pub(super) fn fork(
        account: &Arc<Account>,
        old: &Self,
        private: bool,
    ) -> Result<Arc<Self>, MemoryError> {
        Self::copy_to(account, old, Some(private))
    }
    // Rebinding a budget keeps the original physical lease. Fork alone
    // introduces a new COW relationship, including uncharged root pages.
    fn copy_to(
        account: &Arc<Account>,
        old: &Self,
        fork: Option<bool>,
    ) -> Result<Arc<Self>, MemoryError> {
        old.materialize_native_owner()?;
        let mut permit = old.ownership.claim()?;
        loop {
            let (state, cow, needs_root) = permit.sample(|owner| {
                let state = old.state.load();
                let cow = fork == Some(true)
                    && matches!(
                        state,
                        Residency::RESIDENT | Residency::STORED | Residency::FORK_SHARED
                    )
                    && owner.link.cache().is_none();
                (state, cow, cow && owner.physical.is_none())
            });
            let ticket = state
                .resident()
                .then(|| Ticket::reserve(account))
                .transpose()?;
            let mut root = needs_root
                .then(crate::cgroup_memory::PhysicalCharge::root)
                .transpose()?;
            let Some(owner) = permit.commit(|owner| {
                if needs_root {
                    owner.physical = root.take();
                }
                Ownership {
                    written: None,
                    physical: owner.physical.clone(),
                    link: match &owner.link {
                        Link::Fork(_) | Link::Frozen(..) => Link::None,
                        link => link.clone(),
                    },
                }
            }) else {
                continue;
            };
            let state = if fork.is_some() {
                state.child(cow)
            } else {
                state
            };
            let page = Self {
                account: account.clone(),
                state: AtomicResidency::new(state),
                ownership: Cell::new(owner),
                major: AtomicBool::new(fork.is_none() && old.major.load(Ordering::Relaxed)),
                write: Default::default(),
            };
            // From here Charge::drop owns the RSS refund, including when
            // allocating the Arc fails and drops the unboxed charge.
            if let Some(ticket) = ticket {
                ticket.commit();
            }
            return crate::fork::try_arc(page);
        }
    }
    pub(super) fn fork_pending(&self) -> bool {
        match self.state.load() {
            Residency::FORK_SHARED => true,
            // Even an untouched native extent needs its block proof withdrawn
            // after fork: a later hardware store must not reach the child's
            // retained zero bytes. This marker carries no resident charge.
            Residency::STORED => self.ownership.read(|owner| owner.physical.is_some()),
            _ => false,
        }
    }
    /// Called only after all child RSS admissions and fork policies succeeded.
    pub(super) fn commit_fork(&self) {
        if self.state.load() == Residency::FORK_SHARED {
            return;
        }
        drop(self.ownership.edit(|owner| {
            if owner.link.cache().is_none()
                && owner.physical.is_some()
                && self.state.load() == Residency::RESIDENT
            {
                self.state.store(Residency::FORK_SHARED);
                return owner.link.take_fork();
            }
            Link::None
        }));
    }
    pub(super) fn native(
        account: &Arc<Account>,
        native: &Arc<crate::cgroup_memory::NativeCharge>,
        offset: usize,
    ) -> Arc<Self> {
        Arc::new(Self {
            account: account.clone(),
            state: AtomicResidency::new(Residency::NATIVE),
            ownership: Cell::new(Ownership {
                link: Link::Native(native.clone(), offset),
                ..Default::default()
            }),
            major: AtomicBool::new(false),
            write: Default::default(),
        })
    }
    pub(super) fn promote_native(&self) -> Result<(), MemoryError> {
        if self.state.load() != Residency::NATIVE {
            return self.ensure();
        }
        self.transfer_native(true)
    }
    fn materialize_native_owner(&self) -> Result<(), MemoryError> {
        if self.state.load() != Residency::NATIVE {
            return Ok(());
        }
        self.transfer_native(false)
    }
    fn transfer_native(&self, promote: bool) -> Result<(), MemoryError> {
        let permit = self.ownership.claim()?;
        let Some((native, offset)) = self
            .ownership
            .read(|owner| (self.state.load() == Residency::NATIVE).then(|| owner.link.native()))
        else {
            // A concurrent fork can materialize an untouched extent as
            // ABSENT between the optimistic read and this admission.
            drop(permit);
            return if promote { self.ensure() } else { Ok(()) };
        };
        let resident = promote || native.page_resident(offset)?;
        let ticket = resident
            .then(|| Ticket::reserve(&self.account))
            .transpose()?;
        // The native bitmap transfer is irreversible. A concurrent retirement
        // can discard RSS, but must never cause a second materialization.
        let lease = resident
            .then(crate::cgroup_memory::PhysicalCharge::root)
            .transpose()?;
        let mut physical = native.materialize(offset, lease);
        let (old, extent, live) = self.ownership.edit(|owner| {
            let live = self.state.load() == Residency::NATIVE;
            let extent = core::mem::take(&mut owner.link);
            let old = core::mem::replace(&mut owner.physical, physical.take());
            if live {
                self.state.store(if resident {
                    Residency::RESIDENT
                } else {
                    Residency::STORED
                });
            }
            (old, extent, live)
        });
        drop((old, extent));
        if live && resident {
            ticket.unwrap().commit();
            if promote {
                self.record_fault();
            }
        }
        Ok(())
    }
    pub(super) fn pte_present(&self, bytes: Option<&SharedPage>) -> Result<u8, MemoryError> {
        if self.state.load() == Residency::ZERO {
            Ok(1)
        } else {
            self.page_resident(bytes)
        }
    }
    pub(super) fn page_resident(&self, bytes: Option<&SharedPage>) -> Result<u8, MemoryError> {
        match self.state.load() {
            Residency::NATIVE => bytes.map_or(Ok(1), SharedPage::native_page_resident),
            state if state.owns_rss() => Ok(1),
            _ => Ok(0),
        }
    }
    pub(super) fn present(&self) -> bool {
        self.state.load().present()
    }
    pub(super) fn major_fault(&self) {
        self.major.store(true, Ordering::Relaxed);
    }
    fn record_fault(&self) {
        crate::fault_accounting::fault(self.major.swap(false, Ordering::Relaxed));
    }
    #[inline]
    pub(super) fn retains_contents(&self) -> bool {
        self.state.load().retains_contents()
    }
    pub(super) fn inherited(&self) -> bool {
        let state = self.state.load();
        state.present() || state == Residency::STORED
    }
    /// A real stored read must be admitted before touching user bytes.
    /// Zero loans and already resident pages retain their old fast paths.
    #[inline]
    pub(super) fn read_anonymous(&self) -> Result<(), MemoryError> {
        match self.state.load() {
            Residency::STORED => return self.ensure(),
            Residency::ABSENT => self.note_zero_read(),
            _ => {}
        }
        Ok(())
    }
    pub(super) fn note_zero_read(&self) {
        if self.state.note_zero_read() {
            self.record_fault();
        }
    }
    pub(super) fn resident(&self) -> bool {
        // Only quota membership: bytes are initialized before view publication
        // and shared CPU/native accesses use their own region/ARM ordering.
        // Do not turn accounting into a second acquire on ordinary accesses.
        self.state.load().resident()
    }
    pub(super) fn fork_charge_pending(&self) -> bool {
        self.state.load() == Residency::FORK_SHARED
    }
    pub(super) fn write_ready(&self) -> bool {
        self.state.load().write_ready()
    }
    pub(super) fn read_ready(&self) -> bool {
        self.state.load().read_ready()
    }
    pub(super) fn observe_untracked(&self) {
        self.account.targets.require_scan();
    }
    fn publish_eviction(&self, base: u64) {
        self.account.targets.push(base);
        self.account.reclaim_epoch.fetch_add(1, Ordering::Release);
    }
    /// Commit an address change without acquiring a second cache lease.
    /// A racing invalidation either sees the new base under this same
    /// ownership guard, or has already marked this ticket for republication.
    pub(super) fn relocate_cache(&self, base: u64) {
        debug_assert!(base.is_multiple_of(PAGE_SIZE));
        let stale = self.ownership.edit(|owner| {
            let Link::Cache((_, alias)) = &mut owner.link else {
                return false;
            };
            *alias = base | (*alias & 1);
            self.evicted()
        });
        if stale {
            self.publish_eviction(base);
        }
    }
    pub(super) fn prepare_shmem(&self) {
        self.ownership.edit(|owner| {
            if let Some((cache, _)) = owner.link.cache() {
                owner.physical = cache.existing();
            }
        });
    }
    pub(super) fn adopt_shmem(&self, account: &Arc<Account>) {
        debug_assert!(Arc::ptr_eq(&self.account, account));
        self.state.store(Residency::RESIDENT);
    }
    pub(super) fn attach_cache(
        &self,
        cache: Arc<crate::cgroup_memory::SharedCharge>,
        private: bool,
        base: u64,
    ) {
        debug_assert!(base.is_multiple_of(PAGE_SIZE));
        let next = Link::Cache((cache, base | u64::from(private)));
        let old = self.ownership.edit(|owner| {
            debug_assert!(!matches!(owner.link, Link::Native(..)));
            let prev = core::mem::replace(&mut owner.link, next);
            let old = if self.resident() {
                let physical = owner.link.cache().unwrap().0.existing();
                core::mem::replace(&mut owner.physical, physical)
            } else {
                None
            };
            if private && self.state.load() == Residency::RESIDENT {
                self.state.store(Residency::PRIVATE_CACHE);
            }
            (prev, old)
        });
        drop(old);
        // mremap and account rebinding can move an already stale alias.
        if self.evicted() {
            self.publish_eviction(base);
        }
    }
    pub(super) fn evicted(&self) -> bool {
        self.state.load() == Residency::EVICTED
    }
    pub(super) fn invalidate_cache(
        &self,
        cache: &Arc<crate::cgroup_memory::SharedCharge>,
        evicted: bool,
    ) {
        let (old, released, base) = self.ownership.edit(|owner| {
            let Some((_, mapping)) = owner
                .link
                .cache()
                .filter(|(original, _)| Arc::ptr_eq(original, cache))
            else {
                return (None, false, None);
            };
            let rss = matches!(
                self.state.load(),
                Residency::RESIDENT | Residency::PRIVATE_CACHE
            );
            // The same backing may already have new owners when the mm
            // checkpoint runs. Only the original attached charges are stale,
            // including a cold alias held by a cached execution snapshot.
            let base = if evicted && self.state.load() != Residency::RETIRED {
                self.state.store(Residency::EVICTED);
                Some(*mapping & !1)
            } else {
                if rss {
                    self.state.store(Residency::ABSENT);
                }
                None
            };
            if rss {
                self.account.refund(PAGE_SIZE as usize);
            }
            (owner.physical.take(), rss, base)
        });
        if let Some(base) = base {
            self.publish_eviction(base);
        }
        drop(old);
        if released {
            self.account.notify_release();
        }
    }
    /// Cold I/O preflight only. The final atomic ensure remains authoritative;
    /// a peer already reserving this same page must not get a false quota error.
    pub(super) fn check_available(&self) -> Result<(), MemoryError> {
        if !self.state.load().needs_quota()
            || self.account.available() >= PAGE_SIZE as usize
            || self.ownership.idle(|_| self.state.load().needs_quota()) != Some(true)
        {
            Ok(())
        } else {
            Err(MemoryError::Limit)
        }
    }
    pub(super) fn ensure(&self) -> Result<(), MemoryError> {
        if self.read_ready() {
            return Ok(());
        }
        self.admit(false, || Ok(()))
    }
    pub(super) fn ensure_write(&self) -> Result<(), MemoryError> {
        if self.write_ready() {
            return Ok(());
        }
        self.admit(true, || Ok(()))
    }
    /// Allocate only after the physical reservation, before publishing it.
    /// On failure both the old owner and the write fault remain unchanged.
    pub(super) fn prepare_fork_storage<T>(
        &self,
        allocate: impl FnOnce() -> Result<T, MemoryError>,
    ) -> Result<T, MemoryError> {
        self.admit(true, allocate)
    }
    #[cold]
    fn admit<T>(
        &self,
        write: bool,
        prepare: impl FnOnce() -> Result<T, MemoryError>,
    ) -> Result<T, MemoryError> {
        let mut prepare = Some(prepare);
        let mut storage = None;
        let mut permit = self.ownership.claim()?;
        loop {
            let (action, cache, shared) = permit.sample(|owner| {
                let action = self.state.load().admission(write);
                let shared = action == Admission::CheckForkOwner
                    && owner
                        .physical
                        .as_ref()
                        .is_some_and(|p| Arc::strong_count(p) > 1);
                (action, owner.link.cache().cloned(), shared)
            });
            if action == Admission::Ready {
                drop(permit);
                return match prepare {
                    Some(prepare) => prepare(),
                    None => Ok(storage.unwrap()),
                };
            }
            let first = action == Admission::FirstTouch;
            let ticket = first.then(|| Ticket::reserve(&self.account)).transpose()?;
            let private = cache.as_ref().is_some_and(|(_, mapping)| *mapping & 1 != 0);
            let detach = action == Admission::CopyCache || (first && private && write);
            // A first private store reaches the cache and then obtains its
            // own physical lease. Do not detach before both charges succeed.
            let mut next = match action {
                Admission::FirstTouch => match &cache {
                    Some((cache, _)) if detach => {
                        cache.get()?;
                        crate::cgroup_memory::PhysicalCharge::new()?
                    }
                    Some((cache, _)) => cache.get()?,
                    None => crate::cgroup_memory::PhysicalCharge::new()?,
                },
                Admission::CheckForkOwner if !shared => None,
                Admission::CheckForkOwner | Admission::CopyCache => {
                    crate::cgroup_memory::PhysicalCharge::new()?
                }
                Admission::Ready => unreachable!(),
            };
            // No ownership guard spans allocation. Rechecking a changed
            // lease must never call the allocation callback a second time.
            if let Some(prepare) = prepare.take() {
                storage = Some(prepare()?);
            }
            let keep = action == Admission::CheckForkOwner && !shared;
            let Some((old, link, tracked)) = permit.commit(|owner| {
                let old = if keep {
                    None
                } else {
                    core::mem::replace(&mut owner.physical, next.take())
                };
                let link = if detach {
                    core::mem::take(&mut owner.link)
                } else {
                    Link::None
                };
                let tracked = if first && owner.link.cache().is_some() {
                    owner.physical.clone()
                } else {
                    None
                };
                self.state.store(if private && !write {
                    Residency::PRIVATE_CACHE
                } else {
                    Residency::RESIDENT
                });
                (old, link, tracked)
            }) else {
                continue;
            };
            if let Some(ticket) = ticket {
                ticket.commit();
            }
            drop(permit);
            drop((old, link));
            if let Some(physical) = tracked {
                self.account.track_reclaimer(&physical);
            }
            self.record_fault();
            return Ok(storage.unwrap());
        }
    }
}
/// A joined change of account or coarse-grained admission. Admission can
/// fail, so transfer native ownership and replace file observers only once
/// all target charges and sparse stores exist. Dropping the unpublished
/// charges refunds every staged reservation.
pub(super) struct Rebind<'a> {
    pub(super) account: &'a Arc<Account>,
    pub(super) native: bool,
    transfers: Slots<NativeTransfer>,
    pub(super) files: Slots<(Arc<Page>, Arc<Page>)>,
}
struct NativeTransfer {
    source: Arc<crate::cgroup_memory::NativeCharge>,
    offset: usize,
    target: Arc<Charge>,
    lease: Option<Arc<crate::cgroup_memory::PhysicalCharge>>,
}

impl Rebind<'_> {
    pub(super) fn charge(&mut self, old: &Arc<Charge>) -> Result<Arc<Charge>, MemoryError> {
        if old.state.load() == Residency::NATIVE {
            let (source, offset) = old.ownership.read(|o| o.link.native());
            return self.subpage(&source, offset);
        }
        if Arc::ptr_eq(&old.account, self.account) {
            return Ok(old.clone());
        }
        Charge::copy_to(self.account, old, None)
    }

    pub(super) fn subpage(
        &mut self,
        source: &Arc<crate::cgroup_memory::NativeCharge>,
        offset: usize,
    ) -> Result<Arc<Charge>, MemoryError> {
        let target = Charge::try_new(self.account)?;
        if source.page_resident(offset)? {
            let ticket = Ticket::reserve(self.account)?;
            target.state.store(Residency::RESIDENT);
            ticket.commit();
        } else {
            target.state.store(Residency::STORED);
        }
        let lease = target
            .resident()
            .then(crate::cgroup_memory::PhysicalCharge::root)
            .transpose()?;
        self.transfers.try_push(NativeTransfer {
            source: source.clone(),
            offset,
            target: target.clone(),
            lease,
        })?;
        Ok(target)
    }

    fn publish(self) {
        for transfer in self.transfers {
            let target = transfer.target;
            let physical = transfer.source.materialize(transfer.offset, transfer.lease);
            target.ownership.edit(|owner| {
                debug_assert!(owner.physical.is_none());
                owner.physical = physical;
            });
        }
        for (before, after) in self.files {
            if let Some(b) = &before.backing {
                b.detach(&before.charge);
            }
            after.register_backing();
        }
    }
}

impl Drop for Charge {
    fn drop(&mut self) {
        if self.state.load().owns_rss() {
            self.account.release(PAGE_SIZE as usize);
        }
    }
}
impl Memory {
    /// A checked read of untouched anonymous zeroes needs no resident page.
    /// Hardware exports pay for physical storage, including any write-ready
    /// neighbours granted together. File access and fork also charge each VM.
    pub fn resident_bytes(&self) -> usize {
        if let Some(shared) = self.owner.shared() {
            return shared.borrow().resident_bytes();
        }
        self.owner.mm.account.resident_bytes()
    }
    pub fn peak_resident_bytes(&self) -> usize {
        if let Some(shared) = self.owner.shared() {
            return shared.borrow().peak_resident_bytes();
        }
        self.owner.mm.account.peak_bytes()
    }
    /// Bind a fresh runtime to one aggregate guest budget before workers start.
    pub fn set_total_limit(&mut self, limit: usize) -> Result<(), MemoryError> {
        if let Some(shared) = self.owner.shared() {
            return shared.borrow_mut().set_total_limit(limit);
        }
        // A resumed session retains its original aggregate quota and PSI OFDs.
        if self
            .owner
            .mm
            .account
            .total
            .as_ref()
            .is_some_and(|total| total.limit.load(Ordering::Relaxed) == limit)
        {
            return Ok(());
        }
        self.bind_total(Some(Budget::new(limit)))
    }
    /// An exec address space joins the old VM's aggregate accounting domain.
    pub fn inherit_total_limit(&mut self, old: &Memory) -> Result<(), MemoryError> {
        let total = match old.owner.shared() {
            Some(shared) => shared.borrow().owner.mm.account.total.clone(),
            None => old.owner.mm.account.total.clone(),
        };
        self.bind_total(total)
    }
    fn bind_total(&mut self, total: Option<Arc<Budget>>) -> Result<(), MemoryError> {
        if let Some(shared) = self.owner.shared() {
            return shared.borrow_mut().bind_total(total);
        }
        // Two equally sized budgets may account different VMs. Conversely,
        // joining the very same aggregate must never reserve this mm twice.
        if match (&self.owner.mm.account.total, &total) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        } {
            return Ok(());
        }
        let account = Account::domain(
            self.owner.limit,
            total,
            self.owner
                .mm
                .account
                .cgroup_controlled
                .load(Ordering::Relaxed),
            self.owner
                .mm
                .account
                .userfault_controlled
                .load(Ordering::Relaxed),
        );
        let native = account.native_allowed();
        self.rebind(account, native, self.owner.limit)
    }
    fn rebind(
        &mut self,
        account: Arc<Account>,
        native: bool,
        limit: usize,
    ) -> Result<(), MemoryError> {
        if self.has_accessors() || Arc::get_mut(&mut self.owner.mm).is_none() {
            return Err(MemoryError::InvalidRange);
        }
        // Quiescence alone does not imply publication. Drain the old
        // backend before staging RSS or detaching any mapping. A provider
        // error leaves both the old policy and the unpaid suffix in place.
        self.flush_before_edit()?;
        let same = Arc::ptr_eq(&account, &self.owner.mm.account);
        if same && !native && !account.has_native() {
            // A control which only prevents future grants does not touch
            // existing ordinary owners or file links.
            self.owner.discard_projection();
            self.reset_active_mappings(native);
            return Ok(());
        }
        let peak = self.owner.mm.account.peak_bytes();
        let mut transaction = Rebind {
            account: &account,
            native,
            transfers: Slots::new(),
            files: Slots::new(),
        };
        let mut charges = Slots::new();
        for page in self.owner.frames.iter().flatten() {
            charges.try_push(transaction.charge(&page.charge)?)?;
        }
        let anonymous = self.owner.anonymous.rebind(&mut transaction)?;
        // Host residency may have changed since set_limit sampled the
        // aggregate. Recheck the exact staged pages before the first transfer.
        if account.local.used.load(Ordering::Relaxed) > limit {
            return Err(MemoryError::Limit);
        }

        // No more fallible work. Only the owner may replace the mm roots.
        self.owner.discard_projection();
        self.reset_active_mappings(native);
        transaction.publish();
        for (page, charge) in self.owner.frames.iter_mut().flatten().zip(charges) {
            if Arc::ptr_eq(&page.charge, &charge) {
                continue;
            }
            if let Some(b) = &mut page.backing {
                b.detach(&page.charge);
                b.account_rebound();
            }
            page.charge = charge;
            page.register_backing();
        }
        drop(self.owner.mm.mappings.take());
        self.owner.anonymous = anonymous;
        if same {
            if let Some(native) = account.native.get() {
                native.usage.clear();
            }
        }
        self.invalidate_translations();
        account.record_peak(peak);
        Arc::get_mut(&mut self.owner.mm)
            .expect("joined account")
            .account = account;
        if !same {
            self.owner.mm.rebind_report();
        }
        Ok(())
    }
    pub(super) fn update_resident_limit(
        &mut self,
        limit: usize,
        policy_changed: bool,
    ) -> Result<(), MemoryError> {
        if policy_changed {
            let native = self.owner.mm.account.native_under(limit, None, None);
            self.rebind(self.owner.mm.account.clone(), native, limit)?;
        }
        self.owner
            .mm
            .account
            .local
            .limit
            .store(limit, Ordering::Relaxed);
        self.owner.limit = limit;
        Ok(())
    }
    pub fn cgroup_controlled(&self) -> bool {
        if let Some(shared) = self.owner.shared() {
            return shared.borrow().cgroup_controlled();
        }
        self.owner
            .mm
            .account
            .cgroup_controlled
            .load(Ordering::Relaxed)
    }
    /// Change coarse extent admission only after the original mm's Views join.
    /// Populated old native granules keep their bytes and original ownership;
    /// future pages use the existing individually admitted hardware-page path.
    pub fn set_cgroup_controlled(&mut self, controlled: bool) -> Result<(), MemoryError> {
        if let Some(shared) = self.owner.shared() {
            return shared.borrow_mut().set_cgroup_controlled(controlled);
        }
        self.set_native_control(Some(controlled), None)
    }
    pub(super) fn set_native_control(
        &mut self,
        cgroup: Option<bool>,
        userfault: Option<bool>,
    ) -> Result<(), MemoryError> {
        if cgroup.is_none_or(|value| {
            self.owner
                .mm
                .account
                .cgroup_controlled
                .load(Ordering::Relaxed)
                == value
        }) && userfault.is_none_or(|value| {
            self.owner
                .mm
                .account
                .userfault_controlled
                .load(Ordering::Relaxed)
                == value
        }) {
            return Ok(());
        }
        let native = self
            .owner
            .mm
            .account
            .native_under(self.owner.limit, cgroup, userfault);
        self.rebind(self.owner.mm.account.clone(), native, self.owner.limit)?;
        if let Some(value) = cgroup {
            self.owner
                .mm
                .account
                .cgroup_controlled
                .store(value, Ordering::Relaxed);
        }
        if let Some(value) = userfault {
            self.owner
                .mm
                .account
                .userfault_controlled
                .store(value, Ordering::Relaxed);
        }
        Ok(())
    }
    pub(super) fn fork_account(&self) -> Arc<Account> {
        self.owner.mm.account.fork()
    }
    /// Advisory quota query only. Independent mms can allocate after this
    /// check; guest task creation must use try_fork's fallible accounting.
    pub fn can_fork(&self) -> bool {
        if let Some(shared) = self.owner.shared() {
            return shared.borrow().can_fork();
        }
        self.owner.mm.account.total.as_ref().is_none_or(|total| {
            total
                .used
                .load(Ordering::Relaxed)
                .checked_add(self.resident_bytes())
                .is_some_and(|used| used <= total.limit.load(Ordering::Relaxed))
        })
    }
    pub(super) fn prepare_joined_store(
        &mut self,
        address: u64,
        len: usize,
    ) -> Result<bool, MemoryError> {
        let base = address & !(PAGE_SIZE - 1);
        if len <= (PAGE_SIZE - address % PAGE_SIZE) as usize {
            let frame = self.frame(base).expect("validated write page");
            let original = &mut *self.owner;
            let page = original.frames[frame].as_mut().expect("mapped page");
            let changed = page.reserve_store(
                address,
                original.mm.tracking_mappings(),
                &mut original.edits.explicit,
            )?;
            if page.backing.is_some() || !page.bytes.is_zero() {
                return Ok(changed);
            }
            let bytes = original.allocate_zero(base);
            original.frames[frame].as_mut().unwrap().bytes = bytes;
            return Ok(true);
        }
        let end = address + len as u64;
        let mut changed = false;
        // Reserve the entire range before modifying bytes.
        let original = &mut *self.owner;
        let tracking = original.mm.tracking_mappings();
        for (&at, &frame) in original.pages.range(base..end) {
            let page = original.frames[frame].as_mut().expect("mapped page");
            changed |=
                page.reserve_store(at.max(address), tracking, &mut original.edits.explicit)?;
        }
        for (&at, &frame) in original.pages.range(base..end) {
            let page = original.frames[frame].as_ref().expect("mapped page");
            if page.backing.is_none() && page.bytes.is_zero() {
                let bytes = original.allocate_zero(at);
                original.frames[frame].as_mut().unwrap().bytes = bytes;
                changed = true;
            }
        }
        Ok(changed)
    }
}

impl Page {
    fn reserve_store(
        &mut self,
        address: u64,
        tracking: bool,
        edits: &mut alloc::collections::BTreeSet<u64>,
    ) -> Result<bool, MemoryError> {
        let refreshed = self.refresh_private_backing();
        if self.backing.is_some() {
            self.check_backing(address)?;
            self.prepare_source(address)?;
        }
        self.charge.ensure_write()?;
        // Joined copies can replace PageBytes via Arc::make_mut without a
        // hardware write fault. Retire the previous read-only translation
        // at the same boundary as a fault-driven COW. A unique concurrent
        // page keeps its physical owner, as do writes to a shared file.
        if tracking
            && self.backing.as_ref().is_none_or(|b| !b.shared)
            && (self.bytes.shared().is_none()
                || Arc::strong_count(&self.bytes) > 1
                || self.backing.as_ref().is_some_and(|b| !b.private_current()))
        {
            self.charge.finish_joined_fork();
            edits.insert(address & !(PAGE_SIZE - 1));
        }
        Ok(refreshed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{parallel::Registry, CpuMemory};
    const P: usize = PAGE_SIZE as usize;
    #[test]
    fn superseded_first_touch_refunds_the_ticket_and_does_not_revive_a_retired_mapping() {
        let account = Account::new(PAGE_SIZE as usize);
        let page = Charge::new(&account);
        let mut permit = page.ownership.claim().unwrap();
        permit.sample(|_| ());
        let ticket = Ticket::reserve(&account).unwrap();
        assert_eq!(account.available(), 0);
        assert!(page.check_available().is_ok());
        page.retire_mapping();
        assert!(permit
            .commit(|_| page.state.store(Residency::RESIDENT))
            .is_none());
        drop(ticket);
        drop(permit);
        page.ensure_write().unwrap();
        assert_eq!(page.state.load(), Residency::RETIRED);
        assert_eq!(account.available(), PAGE_SIZE as usize);
        let fresh = page.fresh();
        fresh.ensure_write().unwrap();
        assert_eq!(account.available(), 0);
        drop(fresh);
        assert_eq!(account.available(), PAGE_SIZE as usize);
    }
    #[test]
    fn zero_mapping_native_write_discard_remap_and_quota_follow_reached_pages() {
        let mut m = Memory::new(16 << 20);
        m.set_total_limit(2 * P).unwrap();
        m.map(0x10000, 8 << 20, Permissions::RW).unwrap();
        assert_eq!(m.resident_bytes(), 0);
        assert_eq!(m.read_u64(0x10000), Ok(0));
        assert_eq!(m.read_u64(0x80fff8), Ok(0));
        assert_eq!(m.resident_bytes(), 0);
        m.with_write_chunk(0x10000, 8, |bytes| bytes.fill(17))
            .unwrap();
        m.write_array(0x11000, [42u8]).unwrap();
        assert_eq!(m.resident_bytes(), 2 * P);
        // Virtual admission still succeeds with the entire RSS budget in use.
        let untouched = 0x900000;
        m.map_shared_anonymous(untouched, PAGE_SIZE, Permissions::RW, false)
            .unwrap();
        m.map_shared_anonymous(untouched, PAGE_SIZE, Permissions::R, true)
            .unwrap();
        assert_eq!(m.resident_bytes(), 2 * P);
        m.unmap(untouched, PAGE_SIZE).unwrap();
        assert_eq!(m.write_array(0x12000, [99u8]), Err(MemoryError::Limit));
        assert_eq!(m.read_array::<1>(0x12000), Ok([0]));
        m.discard(0x10000, PAGE_SIZE).unwrap();
        assert_eq!(m.resident_bytes(), P);
        assert_eq!(m.read_u64(0x10000), Ok(0));
        m.write_array(0x12000, [99u8]).unwrap();
        m.remap(0x10000, 3 * PAGE_SIZE, 0x1000000, 3 * PAGE_SIZE, false)
            .unwrap();
        assert_eq!(m.resident_bytes(), 2 * P);
        assert_eq!(m.read_array::<1>(0x1002000), Ok([99]));
        m.unmap(0x1000000, 3 * PAGE_SIZE).unwrap();
        assert_eq!(m.resident_bytes(), 0);
    }
    #[test]
    fn fork_charges_written_pages_and_zero_cow_is_independent() {
        let mut parent = Memory::new(8 * P);
        parent.set_total_limit(2 * P).unwrap();
        parent.map(0x10000, 4 * PAGE_SIZE, Permissions::RW).unwrap();
        parent.write_array(0x10000, [17u8]).unwrap();
        assert!(parent.can_fork());
        let mut child = parent.clone();
        assert!(!parent.can_fork());
        assert_eq!(child.resident_bytes(), P);
        assert_eq!(child.write_array(0x11000, [42u8]), Err(MemoryError::Limit));
        parent.discard(0x10000, PAGE_SIZE).unwrap();
        child.write_array(0x11000, [42u8]).unwrap();
        assert_eq!(parent.read_array::<1>(0x10000), Ok([0]));
        assert_eq!(child.read_array::<1>(0x10000), Ok([17]));
        assert_eq!(parent.read_array::<1>(0x11000), Ok([0]));
        assert_eq!(child.read_array::<1>(0x11000), Ok([42]));
        drop(child);
        parent.write_array(0x10000, [99u8]).unwrap();
    }
    #[test]
    fn fork_of_read_only_sparse_zeros_does_not_consume_the_resident_budget() {
        for retained in [false, true] {
            let mut parent = Memory::new(4 * P);
            parent.set_total_limit(P).unwrap();
            parent.map(0x10000, 1024 * 1024, Permissions::RW).unwrap();
            let mut registry = Registry::default();
            let view = parent.parallel_view(&mut registry).unwrap();
            for address in [0x10000, 0x90000] {
                assert_eq!(view.read_array::<8>(address), Ok([0; 8]));
            }
            let held = if retained {
                Some(view)
            } else {
                drop(view);
                None
            };
            assert_eq!(parent.resident_bytes(), 0);
            let mut child = parent.try_fork().unwrap();
            assert_eq!(child.resident_bytes(), 0);
            assert_eq!(
                parent
                    .owner
                    .mm
                    .account
                    .total
                    .as_ref()
                    .unwrap()
                    .used
                    .load(Ordering::Relaxed),
                0
            );
            child.write_array(0x10000, [41u8]).unwrap();
            assert_eq!(parent.read_array::<1>(0x10000), Ok([0]));
            assert_eq!(parent.write_array(0x10000, [43u8]), Err(MemoryError::Limit));
            drop(child);
            drop(held);
            parent.write_array(0x10000, [43u8]).unwrap();
            assert_eq!(parent.resident_bytes(), P);
        }
    }
    #[test]
    fn fork_quota_race_rolls_back_child_charges_and_preserves_parent_custody() {
        for sparse in [false, true] {
            for retained in [false, true] {
                let mut parent = Memory::new(8 * P);
                parent.set_total_limit(6 * P).unwrap();
                parent
                    .map(
                        0x10000,
                        if sparse { 32 } else { 4 } * PAGE_SIZE,
                        Permissions::RW,
                    )
                    .unwrap();
                let mut registry = Registry::default();
                if sparse {
                    let mut view = parent.parallel_view(&mut registry).unwrap();
                    view.write_array(0x10000, [17u8]).unwrap();
                    view.write_array(0x11000, [23u8]).unwrap();
                    drop(view);
                    parent.publish_joined().unwrap();
                    assert!(
                        parent.owner.pages.is_empty(),
                        "exercise sparse fork charging"
                    );
                } else {
                    parent.write_array(0x10000, [17u8]).unwrap();
                    parent.write_array(0x11000, [23u8]).unwrap();
                }
                let held = retained.then(|| parent.parallel_view(&mut registry).unwrap());
                let mut peer = parent.try_fork().unwrap();
                assert!(parent.can_fork());
                let mut worker = peer.parallel_view(&mut registry).unwrap();
                // Deterministically place another mm's first touch between
                // the formerly authoritative admission check and the fork.
                let mut worker = std::thread::spawn(move || {
                    worker.write_array(0x12000, [29u8]).unwrap();
                    worker
                })
                .join()
                .unwrap();
                let epoch = parent.owner.fork_epoch.get();
                let identity = parent.instruction_identity();
                let total = parent.owner.mm.account.total.as_ref().unwrap();
                assert_eq!(total.used.load(Ordering::Relaxed), 5 * P);
                assert!(matches!(parent.try_fork(), Err(MemoryError::Limit)));
                assert_eq!(total.used.load(Ordering::Relaxed), 5 * P);
                assert_eq!(parent.owner.fork_epoch.get(), epoch);
                assert_eq!(parent.instruction_identity(), identity);
                assert_eq!(parent.read_array::<1>(0x10000), Ok([17]));
                assert_eq!(parent.read_array::<1>(0x11000), Ok([23]));
                // The failed fork reserved one page before failing on its
                // second. This store can use it only if rollback released it.
                worker.write_array(0x13000, [31u8]).unwrap();
                assert_eq!(total.used.load(Ordering::Relaxed), 6 * P);
                drop(worker);
                drop(peer);
                assert_eq!(total.used.load(Ordering::Relaxed), 2 * P);
                let mut child = parent.try_fork().unwrap();
                child.write_array(0x10000, [41u8]).unwrap();
                assert_eq!(parent.read_array::<1>(0x10000), Ok([17]));
                assert_eq!(child.read_array::<1>(0x10000), Ok([41]));
                drop(child);
                drop(held);
                assert_eq!(total.used.load(Ordering::Relaxed), 2 * P);
            }
        }
    }
    #[test]
    fn concurrent_first_stores_share_charges_and_enforce_the_total_before_effects() {
        let mut m = Memory::new(8 * P);
        m.set_total_limit(2 * P).unwrap();
        m.map(0x10000, 4 * PAGE_SIZE, Permissions::RW).unwrap();
        let mut registry = Registry::default();
        let view = m.parallel_view(&mut registry).unwrap();
        assert_eq!(
            m.resident_bytes(),
            0,
            "freezing zero pages does not commit guest bytes"
        );
        std::thread::scope(|scope| {
            for n in 0..8u64 {
                let mut worker = view.clone();
                scope.spawn(move || {
                    for i in 0..2u64 {
                        worker
                            .write_array(0x10000 + i * PAGE_SIZE + n * 64, [n as u8 + 1])
                            .unwrap();
                    }
                });
            }
        });
        assert_eq!(
            m.resident_bytes(),
            2 * P,
            "worker stores count before coordinator commit"
        );
        let mut worker = view.clone();
        assert_eq!(worker.write_array(0x12000, [99u8]), Err(MemoryError::Limit));
        assert_eq!(worker.read_array::<1>(0x12000), Ok([0]));
        drop(worker);
        drop(view);
        m.publish_joined().unwrap();
        assert_eq!(m.resident_bytes(), 2 * P, "commit does not charge twice");
        for n in 0..8u64 {
            assert_eq!(m.read_array::<1>(0x11000 + n * 64), Ok([n as u8 + 1]));
        }
        m.unmap(0x10000, 4 * PAGE_SIZE).unwrap();
        drop(m.parallel_view(&mut registry).unwrap());
        assert_eq!(m.resident_bytes(), 0);
    }
    #[test]
    fn native_worker_and_independent_vm_compete_for_the_same_total() {
        use crate::NativeMemory;
        let mut parent = Memory::new(4 * P);
        parent.set_total_limit(P).unwrap();
        parent.map(0x10000, 2 * PAGE_SIZE, Permissions::RW).unwrap();
        let mut child = parent.clone();
        let mut registry = Registry::default();
        let mut a = parent.parallel_view(&mut registry).unwrap();
        let mut b = child.parallel_view(&mut registry).unwrap();
        let barrier = std::sync::Barrier::new(2);
        let results = std::thread::scope(|s| {
            let t = s.spawn(|| {
                barrier.wait();
                a.fill_with(0x10000, 8, |out| out.fill(17))
            });
            barrier.wait();
            let other = b.write_array(0x10000, [42u8]);
            (t.join().unwrap().is_ok(), other.is_ok())
        });
        assert_ne!(
            results.0, results.1,
            "exactly one VM can commit the only page"
        );
        assert_eq!(parent.resident_bytes() + child.resident_bytes(), P);
    }
}

#[cfg(test)]
mod overcommit_tests {
    use super::*;
    #[test]
    fn untouched_accessible_mappings_and_protection_do_not_spend_ram_quota() {
        let mut memory = Memory::new(2 * PAGE_SIZE as usize);
        memory
            .map(0x10000, 256 * PAGE_SIZE, Permissions::RW)
            .unwrap();
        memory
            .map(0x200000, 256 * PAGE_SIZE, Permissions::NONE)
            .unwrap();
        memory
            .protect(0x200000, 256 * PAGE_SIZE, Permissions::RW)
            .unwrap();
        assert_eq!(memory.resident_bytes(), 0);
        assert_eq!(memory.read_u64(0x10000).unwrap(), 0);
        assert_eq!(memory.read_u64(0x2ff000).unwrap(), 0);
        assert_eq!(memory.resident_bytes(), 0);
        memory.set_limit(PAGE_SIZE as usize).unwrap();
        memory.write_array(0x10000, [17]).unwrap();
        assert_eq!(memory.resident_bytes(), PAGE_SIZE as usize);
        assert_eq!(memory.write_array(0x200000, [19]), Err(MemoryError::Limit));
        memory.unmap(0x10000, PAGE_SIZE).unwrap();
        memory.write_array(0x200000, [19]).unwrap();
        assert_eq!(memory.resident_bytes(), PAGE_SIZE as usize);
    }
}

impl Original {
    fn allocate_zero(&self, base: u64) -> Arc<PageBytes> {
        #[cfg(any(feature = "software-execution", test))]
        if let Some(bytes) = self.mmu.as_ref().and_then(|mmu| mmu.page(base)) {
            return bytes;
        }
        #[cfg(not(any(feature = "software-execution", test)))]
        let _ = base;
        Arc::new(PageBytes::new([0; PAGE_SIZE as usize]))
    }
}
