// SPDX-License-Identifier: GPL-3.0-or-later
//! Private address-space creation under the original mm's structural permit.
use super::*;
use pressure::ForkView;

// Check actual heap usage after a page of address/index pairs. This is
// sampling granularity, independent of mapping count and address-space size.
const BATCH: usize = PAGE_SIZE as usize / core::mem::size_of::<(u64, usize)>();

pub(super) fn try_arc<T>(value: T) -> Result<Arc<T>, MemoryError> {
    #[cfg(target_os = "none")]
    {
        Arc::try_new(value).map_err(|_| MemoryError::Limit)
    }
    #[cfg(not(target_os = "none"))]
    {
        Ok(Arc::new(value))
    }
}

fn isolate(source: &Page) -> Result<Arc<PageBytes>, MemoryError> {
    if !source.charge.retains_contents() || source.bytes.is_zero() {
        return try_arc(PageBytes::Zero);
    }
    #[cfg(target_os = "none")]
    {
        let storage = Box::try_new(source.bytes.snapshot()).map_err(|_| MemoryError::Limit)?;
        try_arc(PageBytes::Heap(storage))
    }
    #[cfg(not(target_os = "none"))]
    {
        try_arc((*source.bytes).clone())
    }
}

fn inherit_charge(
    source: &Arc<Charge>,
    account: &Arc<residency::Account>,
    private: bool,
    cow_parents: &mut Slots<Arc<Charge>>,
) -> Result<Arc<Charge>, MemoryError> {
    let charge = Charge::fork(account, source, private)?;
    if charge.fork_pending() {
        cow_parents.try_push(source.clone())?;
    }
    Ok(charge)
}

fn inherit(
    source: &Page,
    account: &Arc<residency::Account>,
    isolate_bytes: bool,
    cow_parents: &mut Slots<Arc<Charge>>,
) -> Result<Page, MemoryError> {
    let mut page = source.clone();
    if isolate_bytes {
        page.bytes = isolate(source)?;
    }
    page.charge = inherit_charge(
        &source.charge,
        account,
        source
            .backing
            .as_ref()
            .is_none_or(|b| !b.shared && b.private_copy),
        cow_parents,
    )?;
    page.register_backing();
    page.parallel_dirty = false;
    Ok(page)
}

impl Memory {
    /// Take a COW snapshot with transactional resident accounting. The caller
    /// holds this mm's structural custody; independent mms may still allocate
    /// from the shared total. A failed charge drops all tentative child owners
    /// and leaves the parent's translation/epoch state intact.
    pub fn try_fork(&self) -> Result<Self, MemoryError> {
        self.try_fork_for(0)
    }
    pub fn try_fork_for(&self, pid: u32) -> Result<Self, MemoryError> {
        // fork always takes a COW snapshot, including when its parent has threads.
        if let Some(shared) = &self.shared {
            return shared.borrow().try_fork_for(pid);
        }
        // Retained guarded Views require an isolated child copy, not parent
        // COW aliases. Keep the parent's unchanged snapshot/dirty journal and
        // hardware tables. Capture this once: a borrower may finish mid-copy.
        let retained = self.has_parallel_users();
        let mut view = ForkView::begin(self)?;
        let mut inherited = 0usize;
        let account = self.fork_account();
        let identity = NEXT_SPACE.fetch_add(1, Ordering::Relaxed);
        let mut frames = Slots::new();
        let mut cow_parents = Slots::new();
        let mut excluded = BTreeSet::new();
        let mut wiped = BTreeSet::new();
        if !self.vma_policy.nofork.is_empty() || !self.vma_policy.wipe.is_empty() {
            for (i, (&base, &frame)) in self.pages.iter().enumerate() {
                if i.is_multiple_of(BATCH) {
                    if let Some(v) = &view {
                        v.check()?;
                    }
                }
                if self.vma_policy.nofork.contains(base) {
                    excluded.insert(frame);
                } else if self.vma_policy.wipe.contains(base) {
                    wiped.insert(frame);
                }
            }
        }
        for source in self.frames.iter() {
            if frames.len().is_multiple_of(BATCH) {
                if let Some(v) = &mut view {
                    v.grow(inherited, frames.len())?;
                }
            }
            let Some(source) = source else {
                frames.try_push(None)?;
                continue;
            };
            if excluded.contains(&frames.len())
                || source
                    .backing
                    .as_ref()
                    .is_some_and(|b| !b.object.inherit_on_fork())
            {
                excluded.insert(frames.len());
                frames.try_push(None)?;
                continue;
            }
            inherited += 1;
            let page = if wiped.contains(&frames.len()) {
                let mut page = source.clone();
                page.bytes = try_arc(PageBytes::Zero)?;
                page.charge = Charge::try_new(&account)?;
                page.parallel_dirty = false;
                page
            } else {
                let pinned = !self.pinned.is_empty() && self.page_pinned(source);
                inherit(
                    source,
                    &account,
                    (retained || pinned) && source.bytes.shared().is_some(),
                    &mut cow_parents,
                )?
            };
            frames.try_push(Some(page))?;
        }
        if let Some(v) = &mut view {
            v.grow(inherited, frames.len())?;
        }
        let mut free_frames = Slots::new();
        for &slot in self.free_frames.iter() {
            free_frames.try_push(slot)?;
        }
        let anonymous = self.anonymous.try_fork(&account, view.as_ref())?;
        let mut cloned = Self {
            mm: try_arc(Mm::new(identity))?,
            va_limit: self.va_limit,
            max_map_count: self.max_map_count.clone(),
            userfaults: None,
            mmu: self.mmu.as_ref().map(|_| Box::default()),
            pages: self.pages.clone(),
            anonymous,
            parallel_anonymous_dirty: false,
            parallel_anonymous_changes: Vec::new(),
            anonymous_retired: Vec::new(),
            attachments: Default::default(),
            vma_policy: self.vma_policy.clone(),
            locks: Default::default(),
            future_lock: None,
            frames,
            free_frames,
            limit: self.limit,
            account,
            report_cache: RefCell::new(None),
            region_layout: Arc::new(trames_shared::state::SingleWriter::new(
                self.region_layout.read().clone(),
            )),
            image_ranges: self.image_ranges,
            revision: self.revision,
            code_revision: self.code_revision,
            layout_revision: self.layout_revision,
            identity,
            shared: None,
            has_backings: self.has_backings,
            private_invalidation_revision: self.private_invalidation_revision,
            has_external_code: self.has_external_code,
            has_async_sources: self.has_async_sources,
            closed_resources: BTreeMap::new(),
            mm_close_resources: BTreeMap::new(),
            mapping_cleanup: None,
            cpu_borrow_safe: self.cpu_borrow_safe,
            writes: None,
            parallel_cache: None,
            layout_publication: None,
            layout_cold_revision: None,
            layout_wait: Vec::new(),
            pinned: BTreeMap::new(),
            next_pin_sweep: trames_shared::memory::next_weak_sweep(0),
            fork_epoch: Cell::new(0),
            fork_view: None,
            parallel_users: Default::default(),
            parallel_dirty: Vec::new(),
            parallel_mappings: BTreeSet::new(),
        };
        if !excluded.is_empty() {
            cloned.region_layout.edit(|layout| {
                // Exclusions include both MADV_DONTFORK and non-inheritable
                // providers. Drop the address and its layout together.
                for (&base, frame) in &self.pages {
                    if excluded.contains(frame) {
                        cloned.pages.remove(&base);
                        layout.replace(base, base + PAGE_SIZE, None);
                    }
                }
            });
            for frame in excluded {
                cloned.free_frames.try_push(frame)?;
            }
        }
        // A retained worker can have reached pages absent from the coordinator's
        // descriptor table. Fork them through the same COW boundary as pages.
        // Keep parent ownership changes private to this transaction until the
        // child and all its COW charges have been admitted.
        let mut owners = Slots::new();
        // Only a software projection needs an eager execution slot for
        // each COW owner before it can run. Charge its anticipated rows
        // without actually constructing them in the child's Linux mm.
        let mut projected = 0;
        for (i, base) in self.anonymous.try_populated()?.into_iter().enumerate() {
            if self.vma_policy.nofork.contains(base) || self.vma_policy.wipe.contains(base) {
                continue;
            }
            if i.is_multiple_of(BATCH) {
                if let Some(v) = &mut view {
                    v.grow(
                        cloned.pages.len() + projected,
                        cloned.frames.len() + projected,
                    )?;
                }
            }
            let source = &self
                .anonymous
                .containing(base)
                .expect("populated VMA")
                .1
                .template;
            if !retained && source.page.backing.is_none() {
                // Share the actual physical bytes. Neither mm needs a Page,
                // a VMA hole or an execution slot for a sparse COW owner.
                let resident = source.store.get(base);
                let (bytes, pending) = resident.prepare_share()?;
                let charge =
                    inherit_charge(&resident.charge, &cloned.account, true, &mut cow_parents)?;
                if let Some(parent) = pending {
                    owners.try_push(parent)?;
                }
                let range = cloned.anonymous.containing(base).expect("inherited VMA").1;
                range.template.store.inherit(base, bytes, charge)?;
                cloned.fork_epoch.set(1);
                projected += usize::from(cloned.mmu.is_some());
            } else {
                // Explicit file descriptors and isolated copies retain
                // their original provider/immutable storage contract.
                let owner = self.sparse_descriptor(base)?;
                let page = inherit(&owner.page, &cloned.account, retained, &mut cow_parents)?;
                if !retained {
                    if let Some(parent) = owner.into_pending() {
                        owners.try_push(parent)?;
                    }
                }
                cloned.anonymous.remove(base, base + PAGE_SIZE);
                cloned.try_insert_owned_page(base, page)?;
            }
        }
        if let Some(v) = &mut view {
            v.grow(
                cloned.pages.len() + projected,
                cloned.frames.len() + projected,
            )?;
        }
        cloned.apply_fork_policy(&self.vma_policy)?;
        cloned.attachments = self.attachments.fork(&self.vma_policy.nofork, pid);
        if let Some(v) = &view {
            v.check()?;
        }
        cloned.fork_view = view;
        for owner in owners {
            owner.publish();
        }
        // Commit only after every child charge succeeded. No tentative child
        // can execute while it shares a still-writable parent CPU alias.
        if !cow_parents.is_empty() {
            for charge in cow_parents {
                charge.commit_fork();
            }
            self.account.publish_cow();
        }
        if retained {
            self.invalidate_translations();
        } else {
            self.retire_cpu_aliases();
            self.fork_epoch.set(self.fork_epoch.get().wrapping_add(1));
        }
        Ok(cloned)
    }
}
