// SPDX-License-Identifier: GPL-3.0-or-later
//! The executor selects one access type at compile time. A hardware task
//! references its actual mm. Only a software CPU owns translation caches.
use super::*;
use core::sync::atomic::Ordering;
use trames_shared::{IoSignal, IoSubscription};

pub trait AccessContext: Default + Send + Sync + 'static {
    fn worker(&self) -> Self;
    fn statistics(&self) -> MemoryStats;
    fn merge(&mut self, changes: MemoryStats);
    fn reused(&mut self);
}

impl AccessContext for () {
    fn worker(&self) -> Self {}
    fn statistics(&self) -> MemoryStats {
        MemoryStats::default()
    }
    fn merge(&mut self, _: MemoryStats) {}
    fn reused(&mut self) {}
}

/// Task-private policy and references used by the common syscall and
/// scheduler code. No page reference or mapping reader outlives an access.
pub trait TaskAccess: NativeMemory + Clone + Send + 'static {
    type Context: AccessContext;
    const SOFTWARE: bool;
    /// Acquire the original task memory for an operation outside a running
    /// cohort (exit, robust-list handoff or clear_child_tid). The caller has
    /// mm custody. A predecessor may have dropped the last handle with
    /// writes still pending. No other user can finish that publication now.
    /// Only an actual borrower or a layout writer warrants subscription.
    fn acquire(
        memory: &mut Memory,
        context: &mut Self::Context,
    ) -> Result<Option<Self>, MemoryError> {
        // Only a live cohort can lend its access. A cached software
        // translation may outlive all borrowers across mprotect or unmap.
        // Its generation is checked by normal idle admission below.
        if !memory.tasks_idle() {
            return Ok(Self::retained(memory));
        }
        memory.publish_joined()?;
        Self::acquire_idle(memory, context)
    }
    fn acquire_idle(
        memory: &mut Memory,
        context: &mut Self::Context,
    ) -> Result<Option<Self>, MemoryError>;
    /// The executor already completed initialize_mm() under joined custody.
    fn attach_prepared(memory: &mut Memory, context: &mut Self::Context) -> Option<Self>;
    fn retained(memory: &Memory) -> Option<Self>;
    /// Only hardware tasks share a published execution root. A software
    /// translation must still pass through normal group admission.
    fn publish_access(&self) -> Option<PublishedAccess> {
        None
    }
    fn rejoin(_access: &PublishedAccess) -> Option<Self> {
        None
    }
    fn bind_stack_limits(&mut self, limits: Arc<regions::MemoryPolicy>);
    fn commit_domains(&self) -> BTreeSet<(u8, u64)>;
    fn subscribe_layouts(&self, signal: &Arc<IoSignal>) -> Vec<IoSubscription>;
    fn layout_requested(&self) -> bool;
    fn mm(&self) -> &Mm;
    /// Only an execution backend retaining software translations has
    /// dormant address loans. These hooks are paired at worker boundaries.
    fn resume_mappings(&mut self) {}
    fn park_mappings(&mut self) {}
    fn needs_memory_checkpoint(&self) -> bool {
        false
    }

    /// # Safety
    /// Every structural owner is stopped and covered by the caller. No
    /// private byte access or new actor may bypass the resulting cohort.
    unsafe fn admit_group(group: &mut [&mut Self], raw: bool, context: &mut Self::Context);
}

/// Drop this reference after the mm and all its policy/lease references.
/// A woken writer can then immediately take exclusive ownership of the mm.
struct TaskUse(Arc<parallel::Users>);
impl TaskUse {
    fn new(users: &Arc<parallel::Users>) -> Self {
        users.count.fetch_add(1, Ordering::Relaxed);
        Self(users.clone())
    }
}
impl Drop for TaskUse {
    fn drop(&mut self) {
        if self.0.count.fetch_sub(1, Ordering::Release) == 1 {
            if let Some(idle) = self.0.idle.get() {
                idle.notify_atomic();
            }
        }
    }
}

/// One usage reference per independently attached group. All its tasks
/// already share the same mm, image and VA limit. Drop the mm before the
/// last-use notification, even when a scheduler still has a weak reference.
pub(super) struct TaskRoot {
    mm: Arc<Mm>,
    pub(super) va_limit: u64,
    pub(super) image: (u64, u64),
    _usage: TaskUse,
}

/// Cannot keep an mm alive, reopen a joined group, or lend stack policy.
pub struct PublishedAccess(alloc::sync::Weak<TaskRoot>);

#[derive(Clone)]
pub struct TaskMemory {
    pub(super) stack_limits: Option<Arc<regions::MemoryPolicy>>,
    pub(super) root: Arc<TaskRoot>,
}
impl TaskMemory {
    pub fn mm(&self) -> &Mm {
        &self.root.mm
    }
    pub fn fault(&self) -> HardwareFault<'_> {
        HardwareFault::new(&self.root.mm, self.stack_limits.as_ref())
    }
    /// The guest has a synchronous translation withdrawal primitive. Even
    /// with one CPU, take exclusive split custody against other readers.
    #[cfg(any(test, target_os = "none"))]
    pub fn guest_fault(&self) -> HardwareFault<'_> {
        HardwareFault {
            mm: &self.root.mm,
            stack_limits: self.stack_limits.as_ref(),
            actors: hardware::HardwareActors::Verified,
            dirty_tracking: false,
        }
    }
    fn attach(memory: &Memory) -> Self {
        let origin = &*memory.owner;
        Self {
            stack_limits: None,
            root: Arc::new(TaskRoot {
                mm: origin.mm.clone(),
                va_limit: memory.va_limit(),
                image: (origin.code_identity, origin.code_revision),
                _usage: TaskUse::new(origin.task_users.get_or_init(Default::default)),
            }),
        }
    }
}

impl TaskAccess for TaskMemory {
    type Context = ();
    const SOFTWARE: bool = false;
    fn publish_access(&self) -> Option<PublishedAccess> {
        Some(PublishedAccess(Arc::downgrade(&self.root)))
    }
    fn rejoin(access: &PublishedAccess) -> Option<Self> {
        // Upgrade races the last task's drop atomically. A later attachment
        // to the same mm publishes a distinct root, even at the same VA.
        Some(Self {
            stack_limits: None,
            root: access.0.upgrade()?,
        })
    }
    fn acquire_idle(memory: &mut Memory, _: &mut ()) -> Result<Option<Self>, MemoryError> {
        if !memory.try_prepare_hardware()? {
            return Ok(None);
        }
        Ok(memory.attach_hardware())
    }
    fn attach_prepared(memory: &mut Memory, _: &mut ()) -> Option<Self> {
        memory.attach_hardware()
    }
    fn retained(memory: &Memory) -> Option<Self> {
        if let Some(root) = memory.owner.shared() {
            return Self::retained(&root.borrow());
        }
        let o = &*memory.owner;
        if o.projected()
            || o.has_arena()
            || !memory.has_accessors()
            || memory.mapping_cleanup_pending()
            || o.mm.writes.load().is_some_and(|j| j.retry_required())
            || o.mm.file_writes.retry_required()
            || o.mm.file_mappings.pending()
            || o.mm.file_mappings.changed()
            || o.mm
                .layout_publication
                .load()
                .as_ref()
                .is_some_and(|p| p.pending())
            || o.mm.mappings.load().is_none()
        {
            return None;
        }
        Some(Self::attach(memory))
    }
    fn bind_stack_limits(&mut self, limits: Arc<regions::MemoryPolicy>) {
        self.stack_limits = Some(limits);
    }
    fn commit_domains(&self) -> BTreeSet<(u8, u64)> {
        self.root
            .mm
            .provider_domains
            .read()
            .keys()
            .copied()
            .collect()
    }
    fn subscribe_layouts(&self, signal: &Arc<IoSignal>) -> Vec<IoSubscription> {
        let mut subscriptions = self
            .root
            .mm
            .layout_publication
            .load()
            .map_or_else(Vec::new, |p| p.subscribe(signal));
        subscriptions.push(self.root.mm.file_mappings.subscribe(signal));
        subscriptions
    }
    fn layout_requested(&self) -> bool {
        self.root.mm.file_mappings.pending()
            || self
                .root
                .mm
                .layout_publication
                .load()
                .is_some_and(|p| p.pending())
    }
    fn mm(&self) -> &Mm {
        &self.root.mm
    }
    unsafe fn admit_group(_: &mut [&mut Self], _: bool, _: &mut ()) {}
}

impl Memory {
    /// Attach a task once, independent of dispatch count. If another task
    /// already references this root, only a retained borrower is possible.
    pub fn task_memory(&mut self) -> Option<TaskMemory> {
        if let Some(root) = self.owner.shared() {
            return root.borrow_mut().task_memory();
        }
        if self.has_accessors() {
            return TaskMemory::retained(self);
        }
        self.prepare_hardware().ok()?;
        self.attach_hardware()
    }
    /// Attach under the same joined custody that prepared the hardware
    /// backend. Never repeat layout, provider or mapping preparation here.
    pub fn attach_hardware(&self) -> Option<TaskMemory> {
        if let Some(root) = self.owner.shared() {
            return root.borrow().attach_hardware();
        }
        if self.has_accessors() {
            return TaskMemory::retained(self);
        }
        self.hardware_root_ready().then(|| TaskMemory::attach(self))
    }

    // A root stays installed while idle. A pending provider event, layout
    // writer or structural delta requires reconciliation before new users.
    fn hardware_root_ready(&self) -> bool {
        let o = &*self.owner;
        !o.projected()
            && !o.has_arena()
            && o.mm
                .mappings
                .with(|m| m.as_ref().is_some_and(|m| m.hardware))
            && o.edits.explicit.is_empty()
            && !o.edits.sparse
            && o.edits.ranges.is_empty()
            && !o.mm.file_writes.retry_required()
            && !o.mm.file_mappings.pending()
            && !o.mm.file_mappings.changed()
            && !o
                .mm
                .layout_publication
                .with(|p| p.as_ref().is_some_and(|p| p.pending()))
    }

    pub(super) fn service_faults(&mut self) {
        if let Some(report) = self
            .owner
            .mm
            .observed()
            .filter(|r| r.has_demands())
            .cloned()
        {
            report.finish_demands(Some(self));
        }
    }
}

#[cfg(any(feature = "software-execution", test))]
mod software {
    use super::*;
    use crate::parallel::{Registry, View};

    impl AccessContext for Registry {
        fn worker(&self) -> Self {
            self.share()
        }
        fn statistics(&self) -> MemoryStats {
            self.metrics
        }
        fn merge(&mut self, changes: MemoryStats) {
            self.metrics.merge(changes);
        }
        fn reused(&mut self) {
            self.metrics.cache_hits += 1;
        }
    }
    impl TaskAccess for View {
        type Context = Registry;
        const SOFTWARE: bool = true;
        fn acquire_idle(
            memory: &mut Memory,
            context: &mut Registry,
        ) -> Result<Option<Self>, MemoryError> {
            Ok(memory.parallel_view(context))
        }
        fn attach_prepared(memory: &mut Memory, context: &mut Registry) -> Option<Self> {
            memory.parallel_view(context)
        }
        fn retained(memory: &Memory) -> Option<Self> {
            memory.current_parallel_view()
        }
        fn bind_stack_limits(&mut self, limits: Arc<regions::MemoryPolicy>) {
            View::bind_stack_limits(self, limits)
        }
        fn commit_domains(&self) -> BTreeSet<(u8, u64)> {
            View::commit_domains(self)
        }
        fn subscribe_layouts(&self, signal: &Arc<IoSignal>) -> Vec<IoSubscription> {
            View::subscribe_layouts(self, signal)
        }
        fn layout_requested(&self) -> bool {
            View::layout_requested(self)
        }
        fn mm(&self) -> &Mm {
            View::mm(self)
        }
        fn resume_mappings(&mut self) {
            self.refresh_mappings();
        }
        fn park_mappings(&mut self) {
            View::park_mappings(self)
        }
        #[cfg(target_arch = "aarch64")]
        fn needs_memory_checkpoint(&self) -> bool {
            self.raw_checkpoint_requested()
        }
        unsafe fn admit_group(group: &mut [&mut Self], raw: bool, context: &mut Registry) {
            // SAFETY: the task cohort covers all owners; the software
            // implementation additionally checks surviving translations.
            if unsafe {
                if raw {
                    View::try_shared_raw_epoch(group)
                } else {
                    View::try_private_epoch(group)
                }
            } {
                if group.len() == 1 {
                    context.metrics.exclusive_private_views += 1;
                } else {
                    context.metrics.readonly_private_views += group.len() as u64;
                }
            }
        }
    }
}

impl Memory {
    /// Report actual CPU projections, including in mixed products.
    pub fn has_software_translations(&self) -> bool {
        if let Some(root) = self.owner.shared() {
            return root.borrow().has_software_translations();
        }
        #[cfg(any(feature = "software-execution", test))]
        if self.owner.software_cache.is_some() {
            return true;
        }
        self.owner.has_arena()
    }
    pub(super) fn detach_software(&mut self) -> Result<(), MemoryError> {
        #[cfg(any(feature = "software-execution", test))]
        if self.owner.software_cache.is_some() {
            self.flush_before_edit()?;
            self.owner.discard_projection();
            let mut slots = BTreeSet::new();
            slots.extend(self.owner.pages.iter().map(|(&base, _)| base));
            self.owner.edits.explicit.extend(slots);
            self.owner.edits.sparse = true;
        }
        Ok(())
    }
}

impl Memory {
    /// Cold preflight before backend mapping preparation can consult providers.
    /// The root publication remains held until this mm's quiescent commit.
    pub fn admit_parallel_layouts(&mut self) -> bool {
        if let Some(shared) = self.owner.shared() {
            return shared.borrow_mut().admit_parallel_layouts();
        }
        self.prepare_parallel_layouts().is_some()
    }
    pub(crate) fn prepare_parallel_layouts(&mut self) -> Option<Option<Arc<layout::Publication>>> {
        let idle = !self.has_accessors();
        let original = &mut *self.owner;
        original.layout_wait.clear();
        if idle {
            original
                .mm
                .file_mappings
                .pause(Some(&mut original.layout_wait));
        } else if original.mm.file_mappings.pending() {
            return None;
        }
        if !original.layout_wait.is_empty() {
            return None;
        }
        if !self.owner.has_backings {
            return Some(None);
        }
        let previous = self.owner.mm.layout_publication.load();
        if (self.owner.layout_cold_revision == Some(self.owner.revision)
            || self.owner.layout_cold_revision.is_some()
                && self.hardware_mappings()
                && self.owner.edits.explicit.is_empty())
            && previous.as_ref().is_none_or(|p| !p.pending())
        {
            return Some(previous);
        }
        // Only file layout ownership is indexed. No PTE, page descriptor,
        // software translation or address-space image is retained here.
        let original = &mut *self.owner;
        let cold = original.layout_index.is_none()
            || (!original.mm.tracking_mappings() && !original.projected());
        let inventory = original.layout_index.get_or_insert_with(Default::default);
        if cold {
            inventory.reset();
            for (&base, &slot) in &original.pages {
                inventory.update(base, original.frames[slot].as_ref());
            }
        } else {
            for &base in &original.edits.explicit {
                inventory.update(
                    base,
                    original
                        .pages
                        .get(&base)
                        .and_then(|slot| original.frames[*slot].as_ref()),
                );
            }
        }
        if inventory.is_empty() {
            drop(self.owner.mm.layout_publication.take());
            self.owner.layout_cold_revision = Some(self.owner.revision);
            return Some(None);
        }
        let owner = self.memory_report();
        let mut publication = layout::Publication {
            stops: previous
                .as_ref()
                .map(|old| old.stops.clone())
                .unwrap_or_default(),
            ..Default::default()
        };
        let original = &mut *self.owner;
        for (identity, layout) in original.layout_index.as_ref().unwrap().entries() {
            if layout.pending() {
                original.layout_wait.push(layout.clone());
                return None;
            }
            let lease = previous
                .as_ref()
                .and_then(|old| old.leases.get(&identity))
                .cloned()
                .or_else(|| layout.try_read_for(owner.clone(), publication.stops.clone()));
            let Some(lease) = lease else {
                original.layout_wait.push(layout.clone());
                return None;
            };
            publication.leases.insert(identity, lease);
        }
        let publication = Arc::new(publication);
        drop(
            self.owner
                .mm
                .layout_publication
                .replace(Some(publication.clone())),
        );
        self.owner.layout_cold_revision = Some(self.owner.revision);
        Some(Some(publication))
    }
    /// Present only after publication admission yielded to a backing writer.
    /// Subscribe before retrying parallel_view, which rechecks admission.
    pub fn parallel_layout_waits(&self) -> Vec<Arc<layout::Layout>> {
        if let Some(shared) = self.owner.shared() {
            return shared.borrow().parallel_layout_waits();
        }
        self.owner.layout_wait.clone()
    }
}

impl Memory {
    /// Release obsolete cached byte owners without rebuilding the next View.
    /// Retained Views/pins/fork peers keep their own legitimate storage leases.
    /// The count is retired snapshot frames, not physical bytes or host RSS.
    pub fn reclaim_unused(&mut self) -> usize {
        if let Some(shared) = self.owner.shared() {
            return shared.borrow_mut().reclaim_unused();
        }
        if self.has_accessors() {
            return 0;
        }
        if self.has_uncommitted() {
            return 0;
        }
        let generation = backing::private_invalidation_revision();
        self.owner.withdraw_file_changes();
        let mut invalidated = BTreeSet::new();
        let original = &mut *self.owner;
        if original.has_backings && original.private_invalidation_revision != generation {
            // Software-only address spaces have no hardware registrations.
            // Newly edited slots may not yet be in the reverse index.
            let candidates = if original.providers.registered() {
                let mut affected = original.providers.private_candidates();
                affected.extend(original.edits.explicit.iter().copied());
                affected
            } else {
                original.pages.iter().map(|(&base, _)| base).collect()
            };
            for base in candidates {
                let Some(&index) = original.pages.get(&base) else {
                    continue;
                };
                if original.frames[index]
                    .as_mut()
                    .unwrap()
                    .refresh_private_backing()
                {
                    invalidated.insert(base);
                }
            }
        }
        original.private_invalidation_revision = generation;
        if !invalidated.is_empty() {
            original.edits.explicit.extend(invalidated.iter().copied());
            self.invalidate_translations();
        }
        let original = &mut *self.owner;
        original.anonymous.prune(&original.anonymous_retired);
        if !original.projected() {
            original.anonymous_retired.clear();
            return 0;
        }
        #[cfg(any(feature = "software-execution", test))]
        return self.reclaim_translations(&invalidated);
        #[cfg(not(any(feature = "software-execution", test)))]
        0
    }
}

impl Memory {
    pub fn subscribe_joined_fault(
        &mut self,
        wait: &PageWait,
        signal: &Arc<trames_shared::IoSignal>,
    ) -> Result<Vec<trames_shared::IoSubscription>, MemoryError> {
        let mut subscriptions = wait.subscribe(signal);
        if wait.mapping_request() && !wait.ready() {
            let idle = self.subscribe_last_task(signal);
            if self.tasks_idle() {
                drop(idle);
                self.publish_joined()?;
                if let Some(memory) = self.owner.shared() {
                    memory.borrow_mut().service_faults();
                } else {
                    self.service_faults();
                }
            } else {
                subscriptions.push(idle);
            }
        }
        if wait.ready() {
            signal.notify();
        }
        Ok(subscriptions)
    }

    /// Subscribe before checking quiescence. This covers external retained
    /// generations as well as jobs in the current execution queue.
    pub fn subscribe_last_task(
        &self,
        signal: &Arc<trames_shared::IoSignal>,
    ) -> trames_shared::IoSubscription {
        if let Some(memory) = self.owner.shared() {
            return memory.borrow().subscribe_last_task(signal);
        }
        self.owner
            .task_users
            .get_or_init(Default::default)
            .idle
            .get_or_publish(Default::default)
            .subscribe(signal)
    }
    pub fn tasks_idle(&self) -> bool {
        self.owner.shared().map_or_else(
            || !self.has_accessors(),
            |memory| memory.borrow().tasks_idle(),
        )
    }
    pub(crate) fn has_accessors(&self) -> bool {
        self.owner
            .task_users
            .get()
            .is_some_and(|users| users.count.load(Ordering::Acquire) != 0)
    }
    pub fn shared_futex_key(&self, address: u64) -> Result<Option<(u64, u64, u64)>, MemoryError> {
        let address = address & 0x00ffffffffffffff;
        if let Some(shared) = self.owner.shared() {
            return shared.borrow().shared_futex_key(address);
        }
        let page = self.page_for_access(address, 4, Access::Read)?;
        Ok(parallel::shared_futex_page_key(page)
            .map(|(identity, offset)| (identity, offset, address % PAGE_SIZE)))
    }
    /// Complete writes against their original slot owners after all current
    /// task accesses have returned. No translation is created by publication.
    pub fn publish_joined(&mut self) -> Result<(), MemoryError> {
        self.publish_writes(false)
    }
    /// Publish a retired task's writes while guarded external borrows remain.
    /// No private execution actor may run: the unsafe private-epoch admission
    /// contract still forbids concurrent coordinate access. Do not clear this
    /// mm's dirty-word journal until every retained generation returns; a later
    /// borrower can write another frame while a provider is publishing this one.
    pub fn publish_retiring(&mut self) -> Result<(), MemoryError> {
        self.publish_writes(true)?;
        if self.tasks_idle() {
            self.publish_writes(false)?;
        }
        Ok(())
    }
    // Projections observe the result of an original page write. They are
    // disposable. The original mapping supplies the bytes and provider.
    pub(crate) fn release_layout_publication(&mut self) {
        if self.has_accessors() {
            return;
        }
        let original = &mut *self.owner;
        for identity in core::mem::take(&mut original.retiring_layouts) {
            original.mm.file_mappings.published(identity);
        }
        original.withdraw_file_changes();
        original.mm.file_mappings.pause(None);
        if original
            .mm
            .layout_publication
            .load()
            .is_some_and(|p| p.pending())
        {
            drop(self.owner.mm.layout_publication.take());
            self.owner.layout_cold_revision = None;
        }
    }
}

impl Original {
    pub(super) fn withdraw_file_changes(&mut self) {
        self.mm
            .file_mappings
            .withdraw(&self.anonymous, &mut self.edits.ranges);
    }
    #[inline]
    pub(super) fn has_arena(&self) -> bool {
        #[cfg(any(feature = "software-execution", test))]
        {
            self.mmu.is_some()
        }
        #[cfg(not(any(feature = "software-execution", test)))]
        {
            false
        }
    }
    #[inline]
    pub(super) fn projected(&self) -> bool {
        #[cfg(any(feature = "software-execution", test))]
        {
            self.software_cache.is_some()
        }
        #[cfg(not(any(feature = "software-execution", test)))]
        {
            false
        }
    }
    pub(super) fn discard_projection(&mut self) {
        #[cfg(any(feature = "software-execution", test))]
        {
            self.software_cache = None;
            for frame in self.translation_dirty.drain(..) {
                if let Some(page) = self.frames.get_mut(frame).and_then(Option::as_mut) {
                    page.translation_dirty = false;
                }
            }
        }
    }
}

impl Memory {
    pub fn prepare_hardware(&mut self) -> Result<(), MemoryError> {
        self.try_prepare_hardware()?
            .then_some(())
            .ok_or(MemoryError::BackingIo(11))
    }
    fn try_prepare_hardware(&mut self) -> Result<bool, MemoryError> {
        if let Some(shared) = self.owner.shared() {
            return shared.borrow_mut().try_prepare_hardware();
        }
        if self.has_accessors() {
            return Err(MemoryError::BackingIo(95));
        }
        // An existing journal must publish to the previous slot owners
        // before an independent cohort can observe or replace them.
        if self.has_uncommitted() {
            return Err(MemoryError::BackingIo(11));
        }
        if !self.reap_mapping_cleanup()? {
            return Ok(false);
        }
        self.service_faults();
        // CPU reentry alone changes neither the write journal nor the
        // original page table. Keep backend preparation (including TLB
        // generation checks) independent of this cold mapping work.
        let original = &*self.owner;
        if original.mm.tracking_mappings()
            && original.layout_wait.is_empty()
            && (!original.has_backings || original.layout_cold_revision.is_some())
            && !original.providers.needs_refresh()
            && !self.mapping_retirements_pending()
            && self.hardware_root_ready()
        {
            let original = &mut *self.owner;
            original.frames.resume(&original.mm);
            return Ok(true);
        }
        if self.prepare_parallel_layouts().is_none() {
            return Ok(false);
        }
        // A conversion from software execution also invalidates every
        // translation borrowing a pre-transfer host address. No processor
        // can still own such a translation across this boundary.
        self.detach_software()?;
        if !self.owner.pages.is_empty() {
            self.write_set().ok_or(MemoryError::BackingIo(11))?;
        }
        self.prepare_mappings();
        self.owner.fork_view = None;
        #[cfg(any(feature = "software-execution", test))]
        {
            self.owner.mmu = None;
        }
        Ok(true)
    }
}

#[cfg(test)]
mod wake_tests {
    use super::*;

    #[test]
    fn published_access_tracks_one_live_group_without_lending_stack_limits() {
        let mut memory = Memory::default();
        memory.map(0x1000, 4096, Permissions::RW).unwrap();
        let mut owner = memory.task_memory().unwrap();
        let policy = Arc::new(regions::MemoryPolicy::new(4096, 0, 0));
        owner.bind_stack_limits(policy.clone());
        let published = owner.publish_access().unwrap();
        let sibling = owner.clone();
        drop(owner);
        let mut wake = TaskMemory::rejoin(&published).unwrap();
        assert!(core::ptr::eq(wake.mm(), sibling.mm()));
        assert!(wake.stack_limits.is_none());
        wake.bind_stack_limits(Arc::new(regions::MemoryPolicy::new(8192, 0, 0)));
        assert_eq!(wake.stack_limits.as_ref().unwrap().stack(), 8192);
        assert_eq!(sibling.stack_limits.as_ref().unwrap().stack(), 4096);
        drop(sibling);
        assert!(!memory.tasks_idle());
        drop(wake);
        assert!(memory.tasks_idle());
        memory.publish_joined().unwrap();
        memory.protect(0x1000, 4096, Permissions::R).unwrap();
        let next = memory.task_memory().unwrap();
        assert!(TaskMemory::rejoin(&published).is_none());
        assert!(TaskMemory::rejoin(&next.publish_access().unwrap()).is_some());
    }
}
