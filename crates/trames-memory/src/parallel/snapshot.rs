// SPDX-License-Identifier: GPL-3.0-or-later
//! Incremental metadata maintenance at joined coordinator checkpoints.
use super::*;

#[derive(Default)]
pub(super) struct BackingIndex {
    /// Cold msync selection over original MAP_SHARED writeback resources.
    /// No extra field or lookup is added to CPU frames or byte translation.
    pub(super) syncs: BTreeMap<u64, Arc<dyn PageBacking>>,
    leases: BTreeMap<u64, Arc<dyn PageBacking>>,
    layouts: BTreeMap<u64, (Arc<layout::Layout>, usize)>,
    layout_pages: BTreeMap<u64, u64>,
    domains: BTreeMap<u64, BackingDomain>,
    unscoped: BTreeSet<u64>,
    coupled: BTreeMap<(u8, u64), BTreeSet<u64>>,
    /// Only MAP_SHARED pages need entries. No larger per-page CPU descriptor,
    /// backing Arc, or work on ordinary instruction/data translations.
    pub(super) futex: BTreeMap<u64, (u64, u64)>,
}
struct BackingDomain {
    generation: u64,
    pages: BTreeMap<u64, Option<u64>>,
    offsets: BTreeSet<(u64, u64)>,
    unindexed: BTreeSet<u64>,
}
impl BackingIndex {
    pub(super) fn has_layouts(&self) -> bool {
        !self.layouts.is_empty()
    }
    pub(super) fn commit_domains(&self) -> BTreeSet<(u8, u64)> {
        // Content-change domains are not necessarily quiescence dependencies.
        // Stable retained providers permit local mapping commits independently;
        // custom providers keep their original transitive pause boundary.
        self.coupled.keys().copied().collect()
    }
    pub(super) fn insert(
        &mut self,
        base: u64,
        domain: Option<(u64, u64)>,
        backing: &Backed,
        physical: u64,
        futex: Option<(u64, u64)>,
    ) {
        let object = backing.object.as_ref();
        if object.retain_in_view() {
            self.leases.insert(base, backing.object.clone());
        } else {
            self.leases.remove(&base);
        }
        if backing.shared && object.sync_required() {
            self.syncs.insert(base, backing.object.clone());
        }
        if let Some(layout) = object.layout() {
            let identity = layout.identity();
            self.layout_pages.insert(base, identity);
            self.layouts.entry(identity).or_insert((layout, 0)).1 += 1;
        }
        if !object.parallel_commit_isolated() {
            let key = domain.map_or((0, physical), |(id, _)| (1, id));
            self.coupled.entry(key).or_default().insert(base);
        }
        if let Some(key) = futex {
            self.futex.insert(base, key);
        }
        if let Some((identity, generation)) = domain {
            // Adding one new mapping cannot acknowledge changes to old pages.
            let group = self
                .domains
                .entry(identity)
                .or_insert_with(|| BackingDomain {
                    generation,
                    pages: BTreeMap::new(),
                    offsets: BTreeSet::new(),
                    unindexed: BTreeSet::new(),
                });
            let offset = object.parallel_domain_offset();
            group.pages.insert(base, offset);
            if let Some(offset) = offset {
                debug_assert_eq!(offset % PAGE_SIZE, 0);
                group.offsets.insert((offset, base));
            } else {
                group.unindexed.insert(base);
            }
        } else {
            self.unscoped.insert(base);
        }
    }
    fn remove(&mut self, base: u64, domain: Option<(u64, u64)>, physical: u64) {
        self.syncs.remove(&base);
        self.leases.remove(&base);
        if let Some(identity) = self.layout_pages.remove(&base) {
            let entry = self.layouts.get_mut(&identity).expect("indexed layout");
            entry.1 -= 1;
            if entry.1 == 0 {
                self.layouts.remove(&identity);
            }
        }
        self.futex.remove(&base);
        let key = domain.map_or((0, physical), |(id, _)| (1, id));
        if let Some(pages) = self.coupled.get_mut(&key) {
            pages.remove(&base);
            if pages.is_empty() {
                self.coupled.remove(&key);
            }
        }
        if let Some((identity, _)) = domain {
            let group = self.domains.get_mut(&identity).expect("indexed domain");
            if let Some(Some(offset)) = group.pages.remove(&base) {
                group.offsets.remove(&(offset, base));
            } else {
                group.unindexed.remove(&base);
            }
            if group.pages.is_empty() {
                self.domains.remove(&identity);
            }
        } else {
            self.unscoped.remove(&base);
        }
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
    pub(super) fn prepare_parallel_layouts(&mut self) -> Option<Option<Arc<layout::Publication>>> {
        self.owner.layout_wait.clear();
        if !self.owner.has_backings {
            return Some(None);
        }
        if self.owner.parallel_cache.is_none()
            && self.owner.layout_cold_revision == Some(self.owner.revision)
            && self
                .owner
                .layout_publication
                .as_ref()
                .is_none_or(|p| !p.pending())
        {
            return Some(self.owner.layout_publication.clone());
        }
        if let Some(cache) = self
            .owner
            .parallel_cache
            .as_ref()
            .filter(|_| self.owner.parallel_mappings.is_empty())
        {
            if let Some(publication) = &self.owner.layout_publication {
                if !publication.pending() {
                    return Some(Some(publication.clone()));
                }
            } else if !cache.snapshot.backings.has_layouts() {
                return Some(None);
            }
        }
        // Warm checkpoints visit backing objects, not pages. A mapping edit
        // adjusts only its changed virtual pages against the existing index.
        // First compute layout deltas without cloning the full layout BTreeMap:
        // anonymous-only edits and edits within already-leased files reuse the
        // existing Publication directly.
        let mut layouts = if let Some(cache) = &self.owner.parallel_cache {
            let mut deltas: BTreeMap<u64, (Option<Arc<layout::Layout>>, isize)> = BTreeMap::new();
            for base in &self.owner.parallel_mappings {
                let old_id = cache.snapshot.backings.layout_pages.get(base).copied();
                let new_layout = self
                    .owner
                    .pages
                    .get(base)
                    .and_then(|index| self.owner.frames[*index].as_ref())
                    .and_then(|page| page.backing.as_ref())
                    .and_then(|backing| backing.object.layout());
                let new_id = new_layout.as_ref().map(|l| l.identity());
                if old_id == new_id {
                    continue;
                }
                if let Some(id) = old_id {
                    deltas.entry(id).or_insert((None, 0)).1 -= 1;
                }
                if let Some(layout) = new_layout {
                    let id = layout.identity();
                    let entry = deltas.entry(id).or_insert((None, 0));
                    if entry.0.is_none() {
                        entry.0 = Some(layout);
                    }
                    entry.1 += 1;
                }
            }
            let set_changed = deltas.iter().any(|(&id, &(_, delta))| {
                let old_count = cache.snapshot.backings.layouts.get(&id).map_or(0, |e| e.1);
                let new_count = old_count
                    .checked_add_signed(delta)
                    .expect("indexed layout count");
                (old_count == 0) != (new_count == 0)
            });
            if !set_changed {
                if let Some(publication) = &self.owner.layout_publication {
                    if publication.leases.len() == cache.snapshot.backings.layouts.len()
                        && !publication.pending()
                    {
                        return Some(Some(publication.clone()));
                    }
                } else if !cache.snapshot.backings.has_layouts() {
                    return Some(None);
                }
            }
            let mut layouts = cache.snapshot.backings.layouts.clone();
            for (id, (layout, delta)) in deltas {
                if delta == 0 {
                    continue;
                }
                if let Some(entry) = layouts.get_mut(&id) {
                    let next = entry
                        .1
                        .checked_add_signed(delta)
                        .expect("indexed old layout");
                    if next == 0 {
                        layouts.remove(&id);
                    } else {
                        entry.1 = next;
                    }
                } else if delta > 0 {
                    layouts.insert(id, (layout.expect("added layout"), delta as usize));
                }
            }
            layouts
        } else {
            let mut layouts = BTreeMap::new();
            for page in self.owner.frames.iter().flatten() {
                if let Some(layout) = page.backing.as_ref().and_then(|b| b.object.layout()) {
                    layouts.entry(layout.identity()).or_insert((layout, 0)).1 += 1;
                }
            }
            layouts
        };
        if layouts.is_empty() {
            self.owner.layout_publication = None;
            self.owner.layout_cold_revision = Some(self.owner.revision);
            return Some(None);
        }
        let owner = self.memory_report();
        let mut publication = layout::Publication::default();
        for (identity, (layout, _)) in core::mem::take(&mut layouts) {
            if layout.pending() {
                self.owner.layout_wait.push(layout);
                return None;
            }
            let lease = self
                .owner
                .layout_publication
                .as_ref()
                .and_then(|old| old.leases.get(&identity))
                .cloned()
                .or_else(|| layout.try_read(owner.clone()));
            let Some(lease) = lease else {
                self.owner.layout_wait.push(layout);
                return None;
            };
            publication.leases.insert(identity, lease);
        }
        let publication = Arc::new(publication);
        self.owner.layout_publication = Some(publication.clone());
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

#[cfg(test)]
use trames_execution::memory::revocation::HARDWARE_HISTORY_ENTRIES;

impl Snapshot {
    /// Reclaim can retire a cached frame before joined publication. Its
    /// original slot stays in the old index until all changed addresses
    /// have been withdrawn, but must stop resolving immediately.
    #[inline]
    pub(super) fn explicit(&self, base: u64) -> Option<&Frame> {
        self.frames.get(*self.anonymous.index().pages.get(&base)?)
    }
    pub(super) fn entries(
        &self,
        range: core::ops::Range<u64>,
    ) -> impl DoubleEndedIterator<Item = (u64, &Frame)> + '_ {
        self.anonymous
            .index()
            .pages
            .range(range)
            .filter_map(|(&base, &root)| self.frames.get(root).map(|frame| (base, frame)))
    }
    fn remove_frame(&mut self, base: u64) -> Option<Frame> {
        let frame = self
            .frames
            .remove(*self.anonymous.index().pages.get(&base)?)?;
        if frame.has_backing {
            self.backings
                .remove(base, frame.backing_domain, frame.bytes.identity);
        }
        self.dynamic_code_pages -= usize::from(frame.dynamic_code);
        Some(frame)
    }
    fn insert_frame(
        &mut self,
        frame: Frame,
        backing: Option<&Backed>,
        futex: Option<(u64, u64)>,
    ) -> Result<(), MemoryError> {
        self.dynamic_code_pages += usize::from(frame.dynamic_code);
        if let Some(backing) = backing {
            self.backings.insert(
                frame.base,
                frame.backing_domain,
                backing,
                frame.bytes.identity,
                futex,
            );
        }
        self.frames.insert(frame.root_frame, frame)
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
        if self.has_parallel_users() {
            return 0;
        }
        if self.has_uncommitted() {
            return 0;
        }
        let generation = backing::private_invalidation_revision();
        let mut invalidated = BTreeSet::new();
        let original = &mut *self.owner;
        if original.has_backings && original.private_invalidation_revision != generation {
            for (&base, &index) in &original.pages {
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
            original
                .parallel_mappings
                .extend(invalidated.iter().copied());
            self.invalidate_translations();
        }
        let original = &mut *self.owner;
        original.anonymous.prune(&original.anonymous_retired);
        if original.parallel_cache.is_none() {
            original.anonymous_retired.clear();
            return 0;
        }
        let changes = self.anonymous_index_changes();
        let original = &mut *self.owner;
        let cache = original
            .parallel_cache
            .as_mut()
            .expect("retained projection");
        let Some(snapshot) = Arc::get_mut(&mut cache.snapshot) else {
            return 0;
        };
        if snapshot.dirty_pages.pending() {
            return 0; // uncommitted worker effects still own their original frames
        }
        if original.parallel_anonymous_dirty || !changes.is_empty() {
            snapshot.invalidate_tlb_epoch();
            snapshot.refresh_anonymous(&mut original.anonymous, &original.mm, &changes);
            // This software reader can still name old slots until the
            // next join removes their frames. Never authorize that index
            // for a fault between reclaim and the next installation.
            let mappings = snapshot.anonymous.index();
            let current = mappings
                .pages
                .shares_root(&original.pages)
                .then(|| mappings.clone());
            drop(original.mm.mappings.replace(current));
            original.anonymous_retired.clear();
            original.parallel_anonymous_dirty = false;
        }
        let retired: Slots<_> = original
            .parallel_mappings
            .iter()
            .copied()
            .filter(|base| {
                let Some(previous) = snapshot.explicit(*base) else {
                    return false;
                };
                invalidated.contains(base)
                    || original.pages.get(base).is_none_or(|&index| {
                        let page = original.frames[index].as_ref().unwrap();
                        (page.backing.is_none() && page.bytes.is_zero() && !page.charge.resident())
                            || !Arc::ptr_eq(&page.charge, &previous.charge)
                            || (previous.direct && !direct_matches(page, previous))
                            || previous.bytes.source.as_ref().is_some_and(|source| {
                                source.generation() != previous.bytes.source_generation
                            })
                    })
            })
            .collect();
        if !retired.is_empty() {
            snapshot.invalidate_tlb_epoch();
        }
        for base in retired.iter() {
            drop(snapshot.remove_frame(*base));
        }
        Mm::publish_mappings(&mut original.mm, retired.iter().copied(), Vec::new());
        snapshot.refresh_mmu(retired.iter().copied());
        snapshot.dynamic_code = snapshot.dynamic_code_pages != 0 || original.anonymous.executable();
        // Keep source_revision/parallel_mappings unchanged. The next normal
        // preparation still installs new permissions and bytes once.
        retired.len()
    }

    pub(super) fn update_parallel_snapshot(
        &mut self,
        registry: &mut Registry,
        backing_revision: u64,
        publication: Option<Arc<layout::Publication>>,
    ) -> Option<View> {
        let mut cache = self.owner.parallel_cache.take().expect("checked cache");
        // Workers release views before publishing Done. A retained external
        // view uses the immutable full-snapshot path instead. No raw pointer,
        // permission check or guest byte synchronization changes here.
        let snapshot = Arc::get_mut(&mut cache.snapshot).expect("unique joined snapshot");
        snapshot.invalidate_tlb_epoch();
        registry.metrics.incremental_updates += 1;
        let anonymous_changes = self.anonymous_index_changes();
        let mapping_changes = core::mem::take(&mut self.owner.parallel_mappings);
        let mut changed = mapping_changes.clone();
        let dirty = core::mem::take(&mut self.owner.parallel_dirty);
        for index in dirty {
            if let Some(frame) = snapshot.frames.get(index) {
                changed.insert(frame.base);
            }
            if let Some(page) = self.owner.frames[index].as_mut() {
                page.parallel_dirty = false;
            }
        }
        if cache.source_backing_revision != backing_revision {
            registry.metrics.backing_invalidations += 1;
            // Query one live representative per file, not every ELF page after
            // an unrelated SHM write. No provider ownership or Arc is retained
            // here; dropping/unmapping a file keeps its original lifetime.
            let mut candidates = snapshot.backings.unscoped.clone();
            for (&identity, group) in &mut snapshot.backings.domains {
                let Some(base) = group.pages.keys().find(|base| !changed.contains(base)) else {
                    // All old members are already being replaced or removed.
                    continue;
                };
                let root = snapshot.anonymous.index().pages[base];
                let page = self.owner.frames[root].as_ref().expect("backed frame");
                registry.metrics.backing_domain_checks += 1;
                let mut ranges = None;
                match page.parallel_domain() {
                    Some((id, generation)) if id == identity => {
                        if generation == group.generation {
                            continue;
                        }
                        ranges = page.parallel_changes_since(group.generation);
                        group.generation = generation;
                    }
                    // A provider changing its declared domain is conservative.
                    _ => {}
                }
                if let Some(ranges) = ranges {
                    candidates.extend(group.unindexed.iter().copied());
                    for range in ranges {
                        if range.start < range.end {
                            candidates.extend(
                                group
                                    .offsets
                                    .range(((range.start & !(PAGE_SIZE - 1)), 0)..(range.end, 0))
                                    .map(|&(_, base)| base),
                            );
                        }
                    }
                } else {
                    candidates.extend(group.pages.keys().copied());
                }
            }
            // Changed domains retain individual versions and live EOF checks.
            // Unknown providers retain the original conservative preparation.
            for base in candidates {
                if changed.contains(&base) {
                    continue;
                }
                registry.metrics.backing_page_checks += 1;
                let frame = snapshot.explicit(base).expect("indexed provider");
                let page = self.owner.frames[frame.root_frame]
                    .as_ref()
                    .expect("backed frame");
                let backing = page.backing.as_ref().expect("indexed backing");
                if !backing.object.parallel_versioned()
                    || frame.backing_version.load(Ordering::Relaxed) != backing.object.version()
                    || frame.error != page.check_backing(base).err()
                {
                    changed.insert(base);
                }
            }
        }
        registry.metrics.code_invalidations +=
            u64::from(snapshot.code_revision != self.owner.code_revision);
        registry.metrics.incremental_pages += changed.len() as u64;
        // Canonical direct bytes already include file/worker writes. Content
        // publication does not change a frame's mapping schema. Keep its slab
        // position, backing indices and hardware generation untouched.
        // Actual mapping/admission changes and executable code remain on the
        // normal replacement path; unknown providers keep full preparation.
        changed.retain(|base| {
            if mapping_changes.contains(base) {
                return true;
            }
            let Some(frame) = snapshot.explicit(*base) else {
                return true;
            };
            let Some(page) = self
                .owner
                .frames
                .get(frame.root_frame)
                .and_then(Option::as_ref)
            else {
                return true;
            };
            let stable_domain = page.backing.as_ref().is_none_or(|backing| {
                backing.object.parallel_versioned()
                    && page.parallel_domain().map(|(id, _)| id)
                        == frame.backing_domain.map(|(id, _)| id)
            });
            if !frame.direct
                || frame.permissions.execute
                || page.permissions.execute
                || frame.permissions != page.permissions
                || !Arc::ptr_eq(&frame.charge, &page.charge)
                || frame.error.is_some()
                || page.check_backing(*base).is_err()
                || !stable_domain
                || !direct_matches(page, frame)
            {
                return true;
            }
            frame.refresh_content_metadata(page);
            registry.metrics.direct_frame_refreshes += 1;
            false
        });
        // instruction_identity uses this token, not source_backing_revision.
        // Data-only file/SHM writes must not discard every CPU's decoded ELF
        // code. Unknown providers still enter `changed`; executable removals,
        // replacements, version/EOF changes retain conservative invalidation.
        let executable_changed = changed.iter().any(|base| {
            snapshot
                .explicit(*base)
                .is_some_and(|frame| frame.permissions.execute)
                || self.owner.pages.get(base).is_some_and(|&i| {
                    self.owner.frames[i]
                        .as_ref()
                        .is_some_and(|p| p.permissions.execute)
                })
        });
        if snapshot.dirty_pages.word_count() < self.owner.frames.len().div_ceil(64) {
            // All worker writes have been committed. A new bitmap changes no
            // page identity or exclusive-monitor generation.
            debug_assert!(!snapshot.dirty_pages.pending());
            snapshot.dirty_pages = Arc::new(snapshot.dirty_pages.resized(self.owner.frames.len()));
            drop(
                self.owner
                    .mm
                    .writes
                    .replace(Some(snapshot.dirty_pages.clone())),
            );
        }
        // Remove the whole changed set before adding it: munmap may have reused
        // a stable root-frame slot at a different virtual address.
        // Both passes use the same ordered set. Keep the old owners alive
        // through replacement without BTreeMap::from_iter's contiguous sort
        // buffer or a second per-address index.
        let removed: Slots<_> = changed
            .iter()
            .filter_map(|&base| snapshot.remove_frame(base))
            .collect();
        // Resolve the last removal against the old source before swapping roots.
        // Reuse of a root slot at a new VA cannot change an old entry.
        if !snapshot
            .anonymous
            .index()
            .pages
            .shares_root(&self.owner.pages)
        {
            snapshot.anonymous.mappings = self
                .owner
                .observe_mappings(Some(registry.code_epoch.clone()));
        }
        let can_refault = registry.hardware_cow
            && self
                .owner
                .mm
                .observed()
                .is_some_and(MemoryReport::supports_reads);
        let mut previous = removed.iter().peekable();
        for &base in &changed {
            let old = previous.next_if(|frame| frame.base == base);
            let Some(&root_frame) = self.owner.pages.get(&base) else {
                continue;
            };
            self.prepare_shared_storage(base, root_frame, registry);
            let original = &mut *self.owner;
            let page = original.frames[root_frame].as_mut().expect("mapped frame");
            if page
                .backing
                .as_ref()
                .is_some_and(|b| b.object.parallel_key().is_none())
            {
                // Cache is dropped; subsequent attempts retain the original
                // conservative serial behavior for custom backings.
                return None;
            }
            let frame = prepare_frame(
                original.code_identity,
                page,
                base,
                root_frame,
                old,
                can_refault,
                registry,
            )?;
            // Materialization changes the address's authority to an explicit
            // slot. An anonymous token has no slot and can never identify it,
            // even if both mappings refer to the same physical bytes.
            snapshot
                .insert_frame(frame, page.backing.as_ref(), shared_futex_page_key(page))
                .ok()?;
        }
        if self.owner.parallel_anonymous_dirty || !anonymous_changes.is_empty() {
            let joined = !self.has_parallel_users();
            let original = &mut *self.owner;
            snapshot.refresh_anonymous(&mut original.anonymous, &original.mm, &anonymous_changes);
            drop(
                original
                    .mm
                    .mappings
                    .replace(Some(snapshot.anonymous.index().clone())),
            );
            if joined {
                original.anonymous.prune(&original.anonymous_retired);
                original.anonymous_retired.clear();
            }
            original.parallel_anonymous_dirty = false;
        }
        let original = &mut *self.owner;
        Mm::publish_mappings(
            &mut original.mm,
            changed.iter().copied(),
            core::mem::take(&mut original.parallel_anonymous_changes),
        );
        snapshot.refresh_mmu(changed);
        snapshot.dynamic_code = snapshot.dynamic_code_pages != 0 || original.anonymous.executable();
        snapshot.code_identity = original.code_identity;
        snapshot.code_revision = original.code_revision;
        snapshot.external_code = original.has_external_code;
        if executable_changed {
            snapshot.backing_revision = backing_revision;
        }
        cache.source_revision = original.revision;
        cache.source_backing_revision = backing_revision;
        if registry.metrics.incremental_updates.is_multiple_of(256) {
            registry.shared.prune();
        }
        let view = View::new(
            &self.owner.mm,
            cache.snapshot.clone(),
            publication,
            self.owner.vma_policy.nodes.clone(),
        );
        self.owner.parallel_cache = Some(cache);
        Some(view)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn journal_union_keeps_holes_and_merges_across_updates() {
        let mut ranges = vec![20..24, 12..16, 4..12, 6..9, 21..32, 2..2, 4..8];
        trames_execution::memory::changes::merge_ranges(&mut ranges);
        assert_eq!(ranges, [4..16, 20..32]);
    }

    use trames_execution::memory::changes::TableRefresh;

    #[derive(Default)]
    struct Observer(std::sync::Mutex<(u64, Vec<core::ops::Range<u64>>)>);
    impl crate::ExecutionState for Observer {
        fn invalidate_instructions(&self) {}
        fn note_joined_mappings(&self, generation: u64, ranges: &[core::ops::Range<u64>]) {
            let mut last = self.0.lock().unwrap();
            assert!(generation > last.0);
            *last = (generation, ranges.to_vec());
        }
    }

    #[test]
    fn only_the_installed_table_receives_joined_edits_and_can_skip_unchanged_blocks() {
        let mut memory = Memory::default();
        let observer = memory
            .get_or_init_execution_state(|| Ok(Arc::new(Observer::default())))
            .unwrap();
        let mut registry = Registry::default();
        registry.use_hardware();
        memory.prepare_hardware().unwrap();
        let a = PAGE_SIZE;
        let b = 2 * crate::HARDWARE_MAPPING_CHUNK_SIZE;
        memory.map(a, PAGE_SIZE, Permissions::RW).unwrap();
        memory.map(b, PAGE_SIZE, Permissions::RW).unwrap();
        let view = memory.parallel_view(&mut registry).unwrap();
        let old = view.mm().hardware_generation();
        let domain = view.mm().hardware_publication().identity().0;
        let enabled = view.mm().hardware_ranges_enabled();
        assert!(view.has_mapping_in(a, a + PAGE_SIZE));
        assert!(view.has_mapping_in(b, b + PAGE_SIZE));
        assert!(!view.has_mapping_in(a + PAGE_SIZE, b));
        drop(view);
        for i in 0..HARDWARE_HISTORY_ENTRIES + 8 {
            memory
                .protect(
                    b,
                    PAGE_SIZE,
                    if i % 2 == 0 {
                        Permissions::R
                    } else {
                        Permissions::RW
                    },
                )
                .unwrap();
            let view = memory.parallel_view(&mut registry).unwrap();
            if i + 1 == HARDWARE_HISTORY_ENTRIES {
                assert_eq!(
                    view.mm().hardware_mapping_ranges(old).unwrap().count(),
                    HARDWARE_HISTORY_ENTRIES
                );
            }
            assert_eq!(
                view.mm().recorded_ranges(),
                (i + 1).min(HARDWARE_HISTORY_ENTRIES)
            );
            drop(view);
        }
        let view = memory.parallel_view(&mut registry).unwrap();
        assert!(view.mm().hardware_mapping_ranges(old).is_none());
        assert!(matches!(
            view.mm().hardware_mapping_delta(old),
            Err(crate::HardwareMappingReset::HistoryExpired)
        ));
        let current = view.mm().hardware_generation();
        {
            let edit = observer.0.lock().unwrap();
            assert_eq!(edit.0, current);
            assert_eq!(
                edit.1.as_slice(),
                core::slice::from_ref(&(b..b + PAGE_SIZE))
            );
        }
        let refresh = view
            .mm()
            .hardware_table_refresh(&*observer, old, domain, enabled);
        assert_eq!(refresh, TableRefresh::Expired { since: old });
        assert!(refresh.needs_check(current));
        assert!(!refresh.needs_check(old));
        assert_eq!(
            view.mm()
                .hardware_table_refresh(&Observer::default(), old, domain, enabled),
            TableRefresh::All
        );
        assert_eq!(
            view.mm()
                .hardware_table_refresh(&*observer, old, domain, !enabled),
            TableRefresh::All
        );
        assert_eq!(
            view.mm()
                .hardware_table_refresh(&*observer, u64::MAX, domain, enabled),
            TableRefresh::All
        );
        assert_eq!(
            view.mm()
                .hardware_table_refresh(&*observer, current, domain, enabled),
            TableRefresh::Ranges(Vec::new())
        );
        drop(view);
        memory.unmap(b, PAGE_SIZE).unwrap();
        let view = memory.parallel_view(&mut registry).unwrap();
        assert!(!view.has_mapping_in(b, b + PAGE_SIZE));
        assert!(view.has_mapping_in(a, a + PAGE_SIZE));
        assert_eq!(
            view.mm()
                .hardware_table_refresh(&*observer, current, domain, enabled),
            TableRefresh::Ranges(core::iter::once(b..b + PAGE_SIZE).collect())
        );
        drop(view);
        // Check both lazy hardware VMAs and explicit descriptors. Neither
        // leaves a tombstone after unmap, even beyond journal capacity.
        for explicit in [false, true] {
            for i in 2..82 {
                let address = i * crate::HARDWARE_MAPPING_CHUNK_SIZE;
                memory.map(address, PAGE_SIZE, Permissions::RW).unwrap();
                if explicit {
                    memory.materialize_descriptors(address, PAGE_SIZE as usize);
                }
                let view = memory.parallel_view(&mut registry).unwrap();
                assert!(view.has_mapping_in(address, address + PAGE_SIZE));
                assert!(!view.has_mapping_in(
                    address + PAGE_SIZE,
                    address + crate::HARDWARE_MAPPING_CHUNK_SIZE
                ));
                assert_eq!(view.snapshot.explicit(address).is_some(), explicit);
                assert!(view.has_mapping_in(a, a + PAGE_SIZE));
                drop(view);
                memory.unmap(address, PAGE_SIZE).unwrap();
                let view = memory.parallel_view(&mut registry).unwrap();
                assert!(!view.has_mapping_in(address, address + PAGE_SIZE));
                assert!(view.snapshot.explicit(address).is_none());
                drop(view);
            }
        }
        // Replacement has no shared history even for unchanged addresses.
        let mut replacement = Registry::default();
        replacement.use_hardware();
        let view = memory.parallel_view(&mut replacement).unwrap();
        assert_ne!(view.mm().hardware_publication().identity().0, domain);
        assert_eq!(
            view.mm()
                .hardware_table_refresh(&*observer, old, domain, enabled),
            TableRefresh::All
        );
        assert!(view.has_mapping_in(a, a + PAGE_SIZE));
        assert_eq!(memory.resident_bytes(), 0);
    }

    #[test]
    fn joined_table_observes_an_oversized_edit_before_history_discards_it() {
        let mut memory = Memory::default();
        let observer = memory
            .get_or_init_execution_state(|| Ok(Arc::new(Observer::default())))
            .unwrap();
        let mut registry = Registry::default();
        memory
            .map(PAGE_SIZE, 8194 * PAGE_SIZE, Permissions::RW)
            .unwrap();
        memory.materialize_descriptors(PAGE_SIZE, 8194 * PAGE_SIZE as usize);
        let view = memory.parallel_view(&mut registry).unwrap();
        assert_eq!(observer.0.lock().unwrap().0, 0);
        drop(view);
        registry.use_hardware();
        memory.prepare_hardware().unwrap();
        let view = memory.parallel_view(&mut registry).unwrap();
        let old = view.mm().hardware_generation();
        drop(view);
        for page in (1..8195).step_by(2) {
            memory
                .protect(page * PAGE_SIZE, PAGE_SIZE, Permissions::R)
                .unwrap();
        }
        let view = memory.parallel_view(&mut registry).unwrap();
        assert!(view.mm().hardware_mapping_ranges(old).is_none());
        assert!(matches!(
            view.mm().hardware_mapping_delta(old),
            Err(crate::HardwareMappingReset::OversizedChange)
        ));
        let refresh = view.mm().hardware_table_refresh(
            &*observer,
            old,
            view.mm().hardware_publication().identity().0,
            view.mm().hardware_ranges_enabled(),
        );
        assert_eq!(refresh, TableRefresh::Expired { since: old });
        let edit = observer.0.lock().unwrap();
        assert_eq!(edit.0, view.mm().hardware_generation());
        assert!(refresh.needs_check(edit.0));
        assert_eq!(edit.1.len(), 4097);
        for (page, range) in (1..8195).step_by(2).zip(&edit.1) {
            assert_eq!(*range, page * PAGE_SIZE..(page + 1) * PAGE_SIZE);
        }
        assert_eq!(memory.resident_bytes(), 0);
    }

    #[test]
    fn unversioned_provider_storage_replacement_keeps_the_conservative_refresh() {
        struct Backing(std::sync::Mutex<Arc<SharedPage>>);
        impl PageBacking for Backing {
            fn parallel_key(&self) -> Option<(u64, u64)> {
                Some((987654, 0))
            }
            fn inherit_on_fork(&self) -> bool {
                false
            }
            fn shared_page(&self) -> Option<Arc<SharedPage>> {
                Some(self.0.lock().unwrap().clone())
            }
            fn check(&self, _: u64) -> Result<(), MemoryError> {
                Ok(())
            }
            fn read(&self, offset: usize, out: &mut [u8]) -> Result<(), MemoryError> {
                self.0
                    .lock()
                    .unwrap()
                    .with_read(offset, out.len(), |bytes| out.copy_from_slice(bytes));
                Ok(())
            }
            fn write(&self, _: usize, _: &[u8]) -> Result<(), MemoryError> {
                unreachable!()
            }
            fn sync(&self) -> Result<(), MemoryError> {
                Ok(())
            }
            fn version(&self) -> u64 {
                0
            }
            fn writable(&self) -> bool {
                false
            }
            fn next_page(&self, _: u64) -> Result<Arc<dyn PageBacking>, MemoryError> {
                unreachable!()
            }
        }
        let backing = Arc::new(Backing(std::sync::Mutex::new(Arc::new(SharedPage::new(
            [1; PAGE_SIZE as usize],
        )))));
        let mut m = Memory::default();
        m.map_backed(0x1000, vec![backing.clone()], true, Permissions::R, false)
            .unwrap();
        let mut registry = Registry::default();
        let view = m.parallel_view(&mut registry).unwrap();
        assert_eq!(view.read_array::<1>(0x1000).unwrap(), [1]);
        drop(view);
        *backing.0.lock().unwrap() = Arc::new(SharedPage::new([2; PAGE_SIZE as usize]));
        backing_changed();
        let view = m.parallel_view(&mut registry).unwrap();
        assert_eq!(view.read_array::<1>(0x1000).unwrap(), [2]);
        assert_eq!(registry.metrics.incremental_pages, 1);
        drop(view);
        // The provider may be excluded independently of MADV_DONTFORK.
        m.map(0x2000, 2 * PAGE_SIZE, Permissions::RW).unwrap();
        m.materialize_descriptors(0x2000, (2 * PAGE_SIZE) as usize);
        m.advise_fork(0x2000, PAGE_SIZE, 10).unwrap();
        m.write_array(0x3000, [31]).unwrap();
        let mut child = m.try_fork().unwrap();
        assert_eq!(child.owner.pages.len(), 1);
        for base in [0x1000, 0x2000] {
            assert_eq!(
                child.read_array::<1>(base),
                Err(MemoryError::Unmapped(base))
            );
            assert!(m.owner.pages.contains_key(&base));
        }
        assert_eq!(child.read_array::<1>(0x3000), Ok([31]));
        let sibling = child.try_fork().unwrap();
        assert!(child.owner.pages.shares_root(&sibling.owner.pages));
        child.unmap(0x3000, PAGE_SIZE).unwrap();
        assert!(child.owner.pages.is_empty());
        assert_eq!(sibling.read_array::<1>(0x3000), Ok([31]));
        assert_eq!(m.read_array::<1>(0x1000), Ok([2]));
    }

    #[test]
    fn committed_worker_code_writes_refresh_their_frame_metadata() {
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
        let mut registry = Registry::default();
        let mut view = memory.parallel_view(&mut registry).unwrap();
        view.write_array(0x1000, 0xd503201fu32.to_le_bytes())
            .unwrap();
        drop(view);
        memory.commit_parallel().unwrap();
        let view = memory.parallel_view(&mut registry).unwrap();
        assert_eq!(view.fetch_u32(0x1000).unwrap(), 0xd503201f);
        let frame = view.snapshot.explicit(0x1000).unwrap();
        assert_eq!(
            frame.code_revision,
            memory.owner.frames[memory.owner.pages[&0x1000]]
                .as_ref()
                .unwrap()
                .instruction_revision
        );
        drop(view);
        assert_eq!(registry.metrics.full_rebuilds, 1);
        assert_eq!(registry.metrics.incremental_pages, 1);
    }

    #[test]
    fn shared_anonymous_epochs_keep_stable_frames_for_unrelated_and_data_only_changes() {
        for hardware in [false, true] {
            let mut memory = Memory::default();
            memory
                .map_shared_anonymous(0x10000, 64 * PAGE_SIZE, Permissions::RW, false)
                .unwrap();
            let object = memory.owner.frames[memory.owner.pages[&0x10000]]
                .as_ref()
                .unwrap()
                .backing
                .as_ref()
                .unwrap()
                .object
                .clone();
            let mut registry = Registry::default();
            if hardware {
                memory.prepare_hardware().unwrap();
                registry.use_hardware();
            }
            let view = memory.parallel_view(&mut registry).unwrap();
            let before = (view.mm().hardware_generation(), view.fastmem_write_round());
            drop(view);
            backing_changed(); // An unrelated resource wrote; these pages did not.
            let view = memory.parallel_view(&mut registry).unwrap();
            assert_eq!(
                registry.metrics.incremental_pages, 0,
                "unchanged anonymous storage must not rebuild 64 native frames"
            );
            if hardware {
                assert_eq!(
                    (view.mm().hardware_generation(), view.fastmem_write_round()),
                    before
                );
            }
            drop(view);
            object.write(0, &[7]).unwrap();
            let view = memory.parallel_view(&mut registry).unwrap();
            assert_eq!(view.read_array::<1>(0x10000).unwrap(), [7]);
            assert_eq!(view.read_array::<1>(0x11000).unwrap(), [0]);
            assert_eq!(registry.metrics.direct_frame_refreshes, 1);
            assert_eq!(
                registry.metrics.incremental_pages, 1,
                "the changed page still publishes its version and dirty metadata"
            );
            if hardware {
                assert_eq!(
                    (view.mm().hardware_generation(), view.fastmem_write_round()),
                    before,
                    "canonical data writes do not change physical mapping schema"
                );
            }
        }
    }

    #[test]
    fn backing_epochs_refresh_only_backed_pages_and_preserve_aliases_and_cow() {
        let mut memory = Memory::default();
        memory
            .map(0x1000000, 1024 * PAGE_SIZE, Permissions::R)
            .unwrap();
        memory
            .map_shared_anonymous(0x1000, PAGE_SIZE, Permissions::RW, false)
            .unwrap();
        let object = memory.owner.frames[memory.owner.pages[&0x1000]]
            .as_ref()
            .unwrap()
            .backing
            .as_ref()
            .unwrap()
            .object
            .clone();
        memory
            .map_backed(0x3000, vec![object.clone()], true, Permissions::RW, false)
            .unwrap();
        memory
            .map_backed(0x5000, vec![object.clone()], false, Permissions::RW, false)
            .unwrap();
        let mut registry = Registry::default();
        let mut view = memory.parallel_view(&mut registry).unwrap();
        assert_eq!(
            view.snapshot.explicit(0x1000).unwrap().bytes.identity,
            view.snapshot.explicit(0x3000).unwrap().bytes.identity,
        );
        view.write_array(0x1000, [42u8]).unwrap();
        assert_eq!(view.read_array::<1>(0x3000).unwrap(), [42]);
        drop(view);
        memory.commit_parallel().unwrap();
        memory.write_array(0x5000, [88u8]).unwrap();
        object.write(0, &[99]).unwrap();
        let view = memory.parallel_view(&mut registry).unwrap();
        assert_eq!(view.read_array::<1>(0x1000).unwrap(), [99]);
        assert_eq!(view.read_array::<1>(0x3000).unwrap(), [99]);
        assert_eq!(view.read_array::<1>(0x5000).unwrap(), [88]);
        drop(view);
        memory.unmap(0x3000, PAGE_SIZE).unwrap();
        let view = memory.parallel_view(&mut registry).unwrap();
        assert!(view.snapshot.explicit(0x3000).is_none());
        assert_ne!(
            view.snapshot.explicit(0x1000).unwrap().bytes.identity,
            view.snapshot.explicit(0x5000).unwrap().bytes.identity,
        );
        assert_eq!(view.read_array::<1>(0x5000).unwrap(), [88]);
        drop(view);
        assert_eq!(registry.metrics.full_rebuilds, 1);
        assert!(
            registry.metrics.incremental_pages <= 8,
            "{:?}",
            registry.metrics
        );
    }

    #[test]
    fn mapping_churn_updates_only_changed_pages_and_reuses_root_slots() {
        let mut memory = Memory::default();
        memory
            .map(0x10000, 1024 * PAGE_SIZE, Permissions::R)
            .unwrap();
        let mut registry = Registry::default();
        drop(memory.parallel_view(&mut registry).unwrap());
        for iteration in 0..64u64 {
            let base = 0x10000000 + iteration * 4 * PAGE_SIZE;
            memory.reserve(base, 3 * PAGE_SIZE, false).unwrap();
            memory.protect(base, PAGE_SIZE, Permissions::RW).unwrap();
            memory
                .write_array(base, 0xd503201fu32.to_le_bytes())
                .unwrap();
            memory.protect(base, PAGE_SIZE, Permissions::RX).unwrap();
            let view = memory.parallel_view(&mut registry).unwrap();
            assert_eq!(view.fetch_u32(base).unwrap(), 0xd503201f);
            assert!(matches!(
                view.read_array::<1>(base + PAGE_SIZE),
                Err(MemoryError::Permission { .. })
            ));
            assert_eq!(view.read_array::<1>(0x10000).unwrap(), [0]);
            drop(view);
            memory.unmap(base, 3 * PAGE_SIZE).unwrap();
            let view = memory.parallel_view(&mut registry).unwrap();
            assert_eq!(view.read_array::<1>(base), Err(MemoryError::Unmapped(base)));
            drop(view);
        }
        assert_eq!(registry.metrics.full_rebuilds, 1);
        assert_eq!(registry.metrics.full_rebuild_pages, 0);
        assert_eq!(registry.metrics.incremental_pages, 128);
    }

    #[test]
    fn original_slot_index_survives_reclaim_reuse_and_retained_readers() {
        const BASE: u64 = 0x1000_0000;
        const LEN: u64 = 512 * PAGE_SIZE;
        const OLD: u64 = BASE + 17 * PAGE_SIZE;
        const NEW: u64 = BASE + LEN + PAGE_SIZE;
        for hardware in [false, true] {
            let mut mm = Memory::default();
            mm.map(BASE, LEN, Permissions::RW).unwrap();
            mm.materialize_descriptors(BASE, LEN as usize);
            assert_eq!(mm.owner.pages.len(), 512);
            let slot = mm.owner.pages[&OLD];
            let mut registry = Registry::default();
            if hardware {
                mm.prepare_hardware().unwrap();
                registry.use_hardware();
            }
            let first = mm.parallel_view(&mut registry).unwrap();
            assert!(first
                .snapshot
                .anonymous
                .index()
                .pages
                .shares_root(&mm.owner.pages));
            let last = BASE + LEN - PAGE_SIZE;
            let stable = core::ptr::from_ref(first.snapshot.explicit(last).unwrap());
            drop(first);
            mm.commit_parallel().unwrap();
            mm.unmap(OLD, PAGE_SIZE).unwrap();
            assert_eq!(mm.reclaim_unused(), 0, "unmap already retired the slot");
            {
                let old = &mm.owner.parallel_cache.as_ref().unwrap().snapshot;
                assert_eq!(old.anonymous.index().pages.get(&OLD), Some(&slot));
                assert_eq!(stable, core::ptr::from_ref(old.explicit(last).unwrap()));
                assert!(old.explicit(OLD).is_none());
                assert_eq!(old.entries(BASE..BASE + LEN).count(), 511);
                for (base, frame) in old.entries(BASE..BASE + LEN).rev() {
                    assert_eq!(frame.base, base);
                    assert_eq!(frame.root_frame, mm.owner.pages[&base]);
                }
            }
            mm.map(NEW, PAGE_SIZE, Permissions::RW).unwrap();
            mm.materialize_descriptors(NEW, PAGE_SIZE as usize);
            assert_eq!(mm.owner.pages[&NEW], slot);
            mm.write_array(NEW, [35]).unwrap();
            let retained = mm.parallel_view(&mut registry).unwrap();
            assert_eq!(registry.metrics.full_rebuilds, 1);
            assert!(retained
                .snapshot
                .anonymous
                .index()
                .pages
                .shares_root(&mm.owner.pages));
            assert_eq!(retained.snapshot.explicit(NEW).unwrap().root_frame, slot);
            assert!(retained.snapshot.explicit(OLD).is_none());
            assert_eq!(retained.read_array::<1>(NEW), Ok([35]));
            mm.unmap(NEW, PAGE_SIZE).unwrap();
            mm.map(OLD, PAGE_SIZE, Permissions::RW).unwrap();
            mm.materialize_descriptors(OLD, PAGE_SIZE as usize);
            assert_eq!(mm.owner.pages[&OLD], slot);
            mm.write_array(OLD, [71]).unwrap();
            let current = mm.parallel_view(&mut registry).unwrap();
            assert!(!retained
                .snapshot
                .anonymous
                .index()
                .pages
                .shares_root(&mm.owner.pages));
            assert!(current
                .snapshot
                .anonymous
                .index()
                .pages
                .shares_root(&mm.owner.pages));
            assert_eq!(current.read_array::<1>(OLD), Ok([71]));
            assert_eq!(
                current.read_array::<1>(NEW),
                Err(MemoryError::Unmapped(NEW))
            );
            assert_eq!(retained.read_array::<1>(NEW), Ok([35]));
            assert_eq!(
                retained.read_array::<1>(OLD),
                Err(MemoryError::Unmapped(OLD))
            );
        }
    }

    #[test]
    fn reclaim_cannot_republish_an_explicit_slot_after_unmap() {
        let mut m = Memory::unprojected(1 << 24);
        let base = 1 << 35;
        let far = base + (1 << 30);
        m.map_shared_anonymous(base, PAGE_SIZE, Permissions::RW, false)
            .unwrap();
        m.map(far, 1 << 28, Permissions::RW).unwrap();
        let mut registry = Registry::default();
        registry.use_hardware();
        drop(m.parallel_view(&mut registry).unwrap());
        let mm = m.owner.mm.clone();
        assert!(mm.mappings.load().unwrap().pages.get(&base).is_some());
        m.unmap(base, PAGE_SIZE).unwrap();
        m.unmap(far, PAGE_SIZE).unwrap();
        m.reclaim_unused();
        // An old software snapshot still needs its slot index to remove
        // frames. A new install must see a hole or a withdrawn root.
        let result = mm
            .read_root()
            .ok()
            .unwrap()
            .fault_page(base, Some(Access::Read));
        assert!(matches!(result, Ok(None) | Err(MemoryError::InvalidRange)));
        let mut next = m.parallel_view(&mut registry).unwrap();
        next.enable_hardware();
        assert_eq!(
            next.hardware_page_info(base),
            Err(MemoryError::Unmapped(base))
        );
        assert_eq!(
            next.hardware_page_info(far),
            Err(MemoryError::Unmapped(far))
        );
        assert_eq!(
            next.hardware_page_info(far + PAGE_SIZE)
                .unwrap()
                .permissions,
            Permissions::RW
        );
    }

    #[test]
    fn a_recycled_explicit_slot_cannot_be_exported_through_an_old_hardware_frame() {
        let mut m = Memory::unprojected(1 << 24);
        let base = 1 << 35;
        m.map_shared_anonymous(base, PAGE_SIZE, Permissions::RW, false)
            .unwrap();
        let slot = m.owner.pages.get(&base).copied().unwrap();
        let mut registry = Registry::default();
        registry.use_hardware();
        let mut old = m.parallel_view(&mut registry).unwrap();
        old.enable_hardware();
        m.unmap(base, PAGE_SIZE).unwrap();
        m.map_shared_anonymous(base, PAGE_SIZE, Permissions::R, false)
            .unwrap();
        assert_eq!(m.owner.pages.get(&base), Some(&slot));
        let mut current = m.parallel_view(&mut registry).unwrap();
        current.enable_hardware();
        assert_eq!(
            current.hardware_page_info(base).unwrap().permissions,
            Permissions::R
        );
        assert_eq!(old.hardware_page_info(base), Err(MemoryError::InvalidRange));
        let mut extra = [None];
        let result = old
            .try_with_mapping_read(|read| {
                // SAFETY: no running actors and the old slot must not export.
                unsafe {
                    assert_eq!(
                        read.admit_existing_hardware_pages(base, Access::Read, &mut extra),
                        0
                    );
                    read.admit_hardware_page(
                        base,
                        Access::Read,
                        |_| unreachable!(),
                        |_| unreachable!(),
                        |_| unreachable!(),
                    )
                }
            })
            .ok()
            .unwrap();
        assert_eq!(result.err(), Some(MemoryError::InvalidRange));
        assert!(extra[0].is_none());
    }

    #[test]
    fn retained_views_keep_frozen_mappings_when_root_slots_are_reused() {
        let mut memory = Memory::default();
        memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        let mut registry = Registry::default();
        let old = memory.parallel_view(&mut registry).unwrap();
        memory.unmap(0x1000, PAGE_SIZE).unwrap();
        memory.map(0x3000, PAGE_SIZE, Permissions::R).unwrap();
        let new = memory.parallel_view(&mut registry).unwrap();
        assert_eq!(old.read_array::<1>(0x1000).unwrap(), [0]);
        assert_eq!(
            new.read_array::<1>(0x1000),
            Err(MemoryError::Unmapped(0x1000))
        );
        assert_eq!(new.read_array::<1>(0x3000).unwrap(), [0]);
        assert_eq!(registry.metrics.full_rebuilds, 2);
    }
}
