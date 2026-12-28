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
    page.charge = if !isolate_bytes
        && source
            .backing
            .as_ref()
            .and_then(Backed::clean_file_extent)
            .is_some()
    {
        // Keep the explicit provider and permissions, with an absent child
        // PTE. The first real access goes through normal file admission.
        if !page.bytes.is_zero() {
            page.bytes = try_arc(PageBytes::Zero)?;
        }
        Charge::try_new(account)?
    } else {
        if isolate_bytes {
            page.bytes = isolate(source)?;
        }
        inherit_charge(
            &source.charge,
            account,
            source
                .backing
                .as_ref()
                .is_none_or(|b| !b.shared && b.private_copy),
            cow_parents,
        )?
    };
    page.register_backing();
    #[cfg(any(feature = "software-execution", test))]
    {
        page.translation_dirty = false;
    }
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
        if let Some(shared) = self.owner.shared() {
            return shared.borrow().try_fork_for(pid);
        }
        // Retained guarded Views require an isolated child copy, not parent
        // COW aliases. Keep the parent's unchanged snapshot/dirty journal and
        // hardware tables. Capture this once: a borrower may finish mid-copy.
        let retained = self.has_accessors();
        let mut view = ForkView::begin(self)?;
        let mut inherited = 0usize;
        let account = self.fork_account();
        let identity = NEXT_SPACE.fetch_add(1, Ordering::Relaxed);
        let mut frames = Slots::new();
        let mut cow_parents = Slots::new();
        let mut excluded = BTreeSet::new();
        let mut wiped = BTreeSet::new();
        let mut layout = self.owner.mm.region_layout.read().clone();
        let policy = layout.policy.clone();
        if !policy.nofork.is_empty() || !policy.wipe.is_empty() {
            for (i, (&base, &frame)) in self.owner.pages.iter().enumerate() {
                if i.is_multiple_of(BATCH) {
                    if let Some(v) = &view {
                        v.check()?;
                    }
                }
                if policy.nofork.contains(base) {
                    excluded.insert(frame);
                } else if policy.wipe.contains(base) {
                    wiped.insert(frame);
                }
            }
        }
        for source in self.owner.frames.iter() {
            if frames.len().is_multiple_of(BATCH) {
                if let Some(v) = &mut view {
                    v.grow(inherited, frames.len())?;
                }
            }
            let Some(source) = source else {
                frames.try_push(None)?;
                continue;
            };
            if excluded.contains(&frames.len()) || !source.inherit_on_fork() {
                excluded.insert(frames.len());
                frames.try_push(None)?;
                continue;
            }
            inherited += 1;
            let page = if wiped.contains(&frames.len()) {
                let mut page = source.clone();
                page.bytes = try_arc(PageBytes::Zero)?;
                page.charge = Charge::try_new(&account)?;
                #[cfg(any(feature = "software-execution", test))]
                {
                    page.translation_dirty = false;
                }
                page
            } else {
                let pinned = source
                    .bytes
                    .shared()
                    .is_some_and(|storage| storage.pinned());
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
        for &slot in self.owner.free_frames.iter() {
            free_frames.try_push(slot)?;
        }
        let anonymous = self
            .owner
            .anonymous
            .try_fork(&account, view.as_ref(), &mut layout)?;
        let child = Original {
            providers: Default::default(),
            mm: try_arc(Mm::new(
                identity,
                account,
                try_arc(trames_shared::state::SingleWriter::new(layout))?,
                self.owner.mm.has_async_providers(),
            ))?,
            va_limit: self.owner.va_limit,
            max_map_count: self.owner.max_map_count.clone(),
            #[cfg(any(feature = "software-execution", test))]
            mmu: self.owner.mmu.as_ref().map(|_| Box::default()),
            pages: self.owner.pages.clone(),
            anonymous,
            edits: Default::default(),
            anonymous_retired: Vec::new(),
            retiring_layouts: Default::default(),
            attachments: Default::default(),
            future_lock: None,
            frames: slots::Pages::from_table(frames)?,
            free_frames,
            limit: self.owner.limit,
            revision: self.owner.revision,
            code_revision: self.owner.code_revision,
            #[cfg(feature = "native-code")]
            executable_revision: self.owner.executable_revision,
            layout_revision: self.owner.layout_revision,
            code_identity: identity,
            has_backings: self.owner.has_backings,
            private_invalidation_revision: self.owner.private_invalidation_revision,
            has_external_code: self.owner.has_external_code,
            closed_resources: BTreeMap::new(),
            mm_close_resources: BTreeMap::new(),
            mapping_cleanup: None,
            cpu_borrow_safe: self.owner.cpu_borrow_safe,
            task_users: Default::default(),
            #[cfg(any(feature = "software-execution", test))]
            software_cache: None,
            layout_cold_revision: None,
            layout_index: None,
            layout_wait: Vec::new(),
            fork_epoch: Cell::new(0),
            fork_view: None,
            #[cfg(any(feature = "software-execution", test))]
            translation_dirty: Vec::new(),
        };
        #[cfg(target_os = "none")]
        let child = Box::try_new(child).map_err(|_| MemoryError::Limit)?;
        #[cfg(not(target_os = "none"))]
        let child = Box::new(child);
        let mut cloned = Self::local(child);
        if !excluded.is_empty() {
            let original = &mut *cloned.owner;
            original.mm.region_layout.edit(|layout| {
                // Exclusions include both MADV_DONTFORK and non-inheritable
                // providers. Drop the address and its layout together.
                for (&base, frame) in &self.owner.pages {
                    if excluded.contains(frame) {
                        original.pages.remove(&base);
                        layout.replace(base, base + PAGE_SIZE, None);
                    }
                }
            });
            for frame in excluded {
                cloned.owner.free_frames.try_push(frame)?;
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
        for (i, base) in self
            .owner
            .anonymous
            .try_populated()?
            .into_iter()
            .enumerate()
        {
            if policy.nofork.contains(base) || policy.wipe.contains(base) {
                continue;
            }
            if i.is_multiple_of(BATCH) {
                if let Some(v) = &mut view {
                    v.grow(
                        cloned.owner.pages.len() + projected,
                        cloned.owner.frames.len() + projected,
                    )?;
                }
            }
            let source = &self
                .owner
                .anonymous
                .containing(base)
                .expect("populated VMA")
                .1
                .template;
            if !source.page.inherit_on_fork() {
                continue;
            }
            let private = (!retained && source.page.backing.is_none())
                .then(|| source.store.get(base))
                .filter(|resident| !resident.with_anonymous(|bytes, _| bytes.pinned()));
            if let Some(resident) = private {
                // Share the actual physical bytes. Neither mm needs a Page,
                // a VMA hole or an execution slot for a sparse COW owner.
                let (bytes, pending) = resident.prepare_share()?;
                let charge = inherit_charge(
                    resident.charge(),
                    &cloned.owner.mm.account,
                    true,
                    &mut cow_parents,
                )?;
                if let Some(parent) = pending {
                    owners.try_push(parent)?;
                }
                let range = cloned
                    .owner
                    .anonymous
                    .containing(base)
                    .expect("inherited VMA")
                    .1;
                range.template.store.inherit(base, bytes, charge)?;
                cloned.owner.fork_epoch.set(1);
                projected += usize::from(cloned.owner.has_arena());
            } else {
                let isolate = retained || source.page.backing.is_none();
                // Explicit file descriptors and isolated copies retain
                // their original provider/immutable storage contract.
                let owner = self.sparse_descriptor(base)?;
                // The child's sparse VMA already names the exact provider.
                // Avoid copying its clean leaf or retaining the parent's RSS.
                if !isolate
                    && !cloned.owner.has_arena()
                    && source
                        .page
                        .backing
                        .as_ref()
                        .zip(owner.page.backing.as_ref())
                        .is_some_and(|(template, leaf)| template.reconstructs(base, leaf))
                {
                    continue;
                }
                // An inherited private copy needs EOF notifications even
                // before the child installs its first leaf. Register before
                // sampling validity. The unpublished child has no active
                // translations to block a concurrent layout writer.
                if let Some(b) = owner
                    .page
                    .backing
                    .as_ref()
                    .filter(|b| b.private_copy && !cloned.owner.has_arena())
                {
                    let mm = &cloned.owner.mm;
                    if let (Some(layout), Some((_, events))) =
                        (b.object.layout(), b.object.mapping_events())
                    {
                        mm.file_mappings.admit(
                            mm,
                            &layout,
                            events,
                            base,
                            b.file_offset(base),
                            true,
                        )?;
                        if !b.private_current() {
                            mm.file_mappings.forget(
                                layout.identity(),
                                base,
                                base + PAGE_SIZE,
                                b.file_offset(base),
                                false,
                            );
                            continue;
                        }
                    }
                }
                let page = inherit(
                    &owner.page,
                    &cloned.owner.mm.account,
                    isolate,
                    &mut cow_parents,
                )?;
                if !isolate {
                    if let Some(parent) = owner.into_pending() {
                        owners.try_push(parent)?;
                    }
                }
                if source.page.backing.is_some() && !cloned.owner.has_arena() {
                    let range = cloned
                        .owner
                        .anonymous
                        .containing(base)
                        .expect("inherited file VMA")
                        .1;
                    range.template.store.inherit_file(base, page)?;
                    cloned.owner.fork_epoch.set(1);
                } else {
                    cloned.owner.anonymous.remove(base, base + PAGE_SIZE);
                    cloned.try_insert_owned_page(base, page)?;
                }
            }
        }
        if let Some(v) = &mut view {
            v.grow(
                cloned.owner.pages.len() + projected,
                cloned.owner.frames.len() + projected,
            )?;
        }
        cloned.apply_fork_policy(&policy)?;
        // Inherit only the surviving pieces. DONTFORK can cut the middle
        // of a single hardware window and must not discard its two tails.
        self.owner
            .anonymous
            .inherit_windows(&cloned.owner.anonymous, &cloned.owner.mm)?;
        cloned.owner.attachments = self.owner.attachments.fork(&policy.nofork, pid);
        if let Some(v) = &view {
            v.check()?;
        }
        cloned.owner.fork_view = view;
        for owner in owners {
            owner.publish();
        }
        // Commit only after every child charge succeeded. No tentative child
        // can execute while it shares a still-writable parent CPU alias.
        if !cow_parents.is_empty() {
            for charge in cow_parents {
                charge.commit_fork();
            }
            self.owner.mm.account.publish_cow();
        }
        if retained {
            self.invalidate_translations();
        } else {
            #[cfg(any(feature = "software-execution", test))]
            self.retire_cpu_aliases();
            self.owner
                .fork_epoch
                .set(self.owner.fork_epoch.get().wrapping_add(1));
        }
        Ok(cloned)
    }
}
