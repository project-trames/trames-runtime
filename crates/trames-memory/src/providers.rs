// SPDX-License-Identifier: GPL-3.0-or-later
//! Invalidation follows contiguous file mappings. This has no PFN, byte
//! pointer, permissions cache or page table. Only the structural mm owner
//! visits it, before returning to user execution after a file event.
use crate::{Page, PAGE_SIZE};
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::ops::Range;
use trames_shared::{
    intervals::{Index, Ranges},
    state::Catalog,
};

/// Runs index virtual addresses. The key can include a wrapping offset
/// difference so that consecutive file offsets coalesce, but aliases do not.
pub(super) struct Runs<T>(BTreeMap<u64, (u64, T)>);
impl<T> Default for Runs<T> {
    fn default() -> Self {
        Self(BTreeMap::new())
    }
}
impl<T: Copy + Eq> Runs<T> {
    pub(super) fn clear(&mut self) {
        self.0.clear();
    }
    pub(super) fn replace(&mut self, base: u64, new: Option<T>) -> Option<T> {
        let stop = base + PAGE_SIZE;
        let mut old = None;
        if let Some((&start, &(end, value))) = self
            .0
            .range(..=base)
            .next_back()
            .filter(|(_, (end, _))| base < *end)
        {
            if Some(value) == new {
                return new;
            }
            old = Some(value);
            if start < base {
                self.0.get_mut(&start).unwrap().0 = base;
            } else {
                self.0.remove(&start);
            }
            if end > stop {
                self.0.insert(stop, (end, value));
            }
        }
        if let Some(value) = new {
            let mut end = stop;
            if let Some(&(until, key)) = self.0.get(&stop) {
                if key == value {
                    self.0.remove(&stop);
                    end = until;
                }
            }
            if let Some((_, (last, key))) = self.0.range_mut(..base).next_back() {
                if *last == base && *key == value {
                    *last = end;
                    return old;
                }
            }
            self.0.insert(base, (end, value));
        }
        old
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Watch {
    Domain {
        identity: u64,
        generation: u64,
        offset: Option<u64>,
        code: bool,
    },
    // No range notification. The provider's canonical slot supplies the
    // actual permissions/bytes. No borrowed pointer survives a provider call.
    Unknown,
    Permanent,
}

#[derive(Clone, Copy, Eq, PartialEq)]
struct Provider {
    watch: Watch,
    coupled: Option<(u8, u64)>,
}

/// Registration belongs to the original mm. Apply a whole joined edit
/// before publishing, including a remove and re-add of the same provider.
type Domain = (u8, u64);
pub(super) type Domains = trames_shared::state::SingleWriter<BTreeMap<Domain, usize>>;
#[derive(Default)]
pub(super) struct DomainChanges(BTreeMap<Domain, isize>);
impl DomainChanges {
    pub(super) fn publish(self, mm: &crate::Mm) {
        if self.0.is_empty() {
            return;
        }
        mm.provider_domains.edit(|counts| {
            for (domain, delta) in self.0 {
                let next = counts
                    .get(&domain)
                    .copied()
                    .unwrap_or(0)
                    .checked_add_signed(delta)
                    .expect("provider registration balance");
                if next == 0 {
                    counts.remove(&domain);
                } else {
                    counts.insert(domain, next);
                }
            }
        });
    }
}
// Identify the subscription as well as the source. A callback holding
// an obsolete listener cannot invalidate a later mapping of the same file.
type Events = BTreeMap<(u64, u64), Ranges>;
type Pending = Catalog<Events>;
fn take_pending(pending: &Pending) -> Events {
    if pending.inspect(BTreeMap::is_empty) {
        BTreeMap::new()
    } else {
        pending.edit(core::mem::take)
    }
}
struct Listener {
    pending: Arc<Pending>,
    key: (u64, u64),
}
impl Listener {
    fn register(
        pending: &Arc<Pending>,
        identity: u64,
        events: &trames_shared::ChangeSource,
    ) -> Arc<Self> {
        let listener = Arc::new(Self {
            pending: pending.clone(),
            key: (identity, crate::new_backing_identity()),
        });
        let sink: Arc<dyn trames_shared::ChangeListener> = listener.clone();
        events.subscribe(&sink);
        listener
    }
}
impl trames_shared::ChangeListener for Listener {
    fn changed(&self) {
        self.changed_range(0..u64::MAX);
    }
    fn resized(&self, old: u64, new: u64) {
        // The retained partial EOF page is zeroed in place. Only complete
        // pages which crossed EOF gained or lost a possible translation.
        let first = old.min(new).div_ceil(PAGE_SIZE);
        let last = old.max(new).div_ceil(PAGE_SIZE);
        if first < last {
            self.changed_range(first.saturating_mul(PAGE_SIZE)..last.saturating_mul(PAGE_SIZE));
        }
    }
    fn changed_range(&self, bytes: Range<u64>) {
        self.pending.edit(|set| {
            set.entry(self.key)
                .or_default()
                .insert(bytes.start, bytes.end);
        });
    }
}

fn affected(
    run: Range<u64>,
    delta: Option<u64>,
    changes: &Ranges,
    mut visit: impl FnMut(Range<u64>),
) {
    let Some(offset) = delta else {
        visit(run);
        return;
    };
    let first = run.start.wrapping_add(offset);
    let limit = first.saturating_add(run.end - run.start);
    for (lo, hi) in changes.pieces(first, limit) {
        let begin = run.start + ((lo - first) & !(PAGE_SIZE - 1));
        let stop = run.start + (hi - first).next_multiple_of(PAGE_SIZE);
        visit(begin..stop);
    }
}

struct Group {
    listener: Arc<Listener>,
    // Source events carry the effect itself. Sampling a later generation
    // after draining the queue could swallow a different range still pending.
    runs: Runs<Option<u64>>,
}

#[derive(Default)]
pub(super) struct Providers {
    registered: bool,
    pending: Arc<Pending>,
    by_address: Runs<u64>,
    by_source: BTreeMap<u64, Group>,
    // Only providers without a notification contract need polling.
    runs: Runs<Provider>,
}
impl Providers {
    // Only providers with no reliable event source need a joined poll.
    // Event subscriptions remain attached across ordinary CPU reentry.
    pub(super) fn needs_refresh(&self) -> bool {
        !self.registered || !self.runs.0.is_empty() || !self.pending.inspect(BTreeMap::is_empty)
    }
    pub(super) fn registered(&self) -> bool {
        self.registered
    }
    pub(super) fn update(&mut self, changes: &mut DomainChanges, base: u64, slot: Option<&Page>) {
        let event = slot.and_then(|page| {
            let object = &page.backing.as_ref()?.object;
            let (id, source) = object.mapping_events()?;
            debug_assert!(object.parallel_commit_isolated());
            Some((id, source, object))
        });
        let id = event.map(|e| e.0);
        if let Some(old) = self
            .by_address
            .replace(base, id)
            .filter(|old| Some(*old) != id)
        {
            let group = self
                .by_source
                .get_mut(&old)
                .expect("registered mapping source");
            group.runs.replace(base, None);
            if group.runs.0.is_empty() {
                self.by_source.remove(&old);
            }
        }
        if let Some((identity, source, object)) = event {
            let group = self.by_source.entry(identity).or_insert_with(|| Group {
                listener: Listener::register(&self.pending, identity, source),
                runs: Runs::default(),
            });
            let offset = object
                .parallel_domain_offset()
                .map(|p| p.wrapping_sub(base));
            group.runs.replace(base, Some(offset));
        }
        let slot = slot.filter(|_| id.is_none());
        let next = slot.and_then(|page| {
            let backing = page.backing.as_ref()?;
            let object = &backing.object;
            let domain = page.parallel_domain();
            let coupled = (!object.parallel_commit_isolated()).then(|| {
                domain.map_or_else(
                    || {
                        let identity = object
                            .parallel_key()
                            .map(|key| key.0)
                            .or_else(|| object.shared_page().map(|bytes| bytes.identity))
                            .unwrap_or_else(|| Arc::as_ptr(object).cast::<()>() as u64);
                        (0, identity)
                    },
                    |(id, _)| (1, id),
                )
            });
            let watch = if object.fixed_storage() && !page.permissions.execute {
                coupled?;
                Watch::Permanent
            } else if let Some((identity, generation)) = domain {
                Watch::Domain {
                    identity,
                    generation,
                    offset: object
                        .parallel_domain_offset()
                        .map(|offset| offset.wrapping_sub(base)),
                    code: page.permissions.execute,
                }
            } else {
                Watch::Unknown
            };
            Some(Provider { watch, coupled })
        });
        let old = self.runs.replace(base, next);
        let previous = old.and_then(|p| p.coupled);
        let current = next.and_then(|p| p.coupled);
        if previous == current {
            return;
        }
        if let Some(domain) = previous {
            *changes.0.entry(domain).or_default() -= 1;
        }
        if let Some(domain) = current {
            *changes.0.entry(domain).or_default() += 1;
        }
    }
    pub(super) fn finish_registration(&mut self) {
        self.registered = true;
    }

    // Never call a provider with the notification queue locked. A racing
    // publication belongs to this pass or stays pending for the next one.
    pub(super) fn private_candidates(&self) -> BTreeSet<u64> {
        let mut addresses = BTreeSet::new();
        let pending = self.pending.inspect(Clone::clone);
        for (key, changes) in pending {
            let Some(group) = self.by_source.get(&key.0).filter(|g| g.listener.key == key) else {
                continue;
            };
            for (&start, &(end, offset)) in &group.runs.0 {
                affected(start..end, offset, &changes, |va| {
                    addresses.extend(va.step_by(PAGE_SIZE as usize));
                });
            }
        }
        for (&start, &(end, _)) in &self.runs.0 {
            addresses.extend((start..end).step_by(PAGE_SIZE as usize));
        }
        addresses
    }

    // Updates to the actual slots have already split or removed the
    // corresponding runs. The first slot is therefore a live representative.
    pub(super) fn changes<'a>(
        &mut self,
        page: impl Fn(u64) -> &'a Page,
        changed: &mut BTreeSet<u64>,
        ranges: &mut Vec<Range<u64>>,
    ) {
        for (key, changes) in take_pending(&self.pending) {
            let Some(group) = self.by_source.get(&key.0).filter(|g| g.listener.key == key) else {
                continue;
            };
            for (&start, &(end, offset)) in &group.runs.0 {
                affected(start..end, offset, &changes, |va| ranges.push(va));
            }
        }
        for (&start, (end, provider)) in &mut self.runs.0 {
            match &mut provider.watch {
                Watch::Permanent => continue,
                Watch::Unknown => ranges.push(start..*end),
                Watch::Domain {
                    identity,
                    generation,
                    offset,
                    ..
                } => {
                    let source = page(start);
                    let Some((id, current)) =
                        source.parallel_domain().filter(|(id, _)| *id == *identity)
                    else {
                        changed.extend((start..*end).step_by(PAGE_SIZE as usize));
                        continue;
                    };
                    debug_assert_eq!(id, *identity);
                    if current == *generation {
                        continue;
                    }
                    let previous = core::mem::replace(generation, current);
                    let Some(delta) = *offset else {
                        ranges.push(start..*end);
                        continue;
                    };
                    let Some(changes) = source.parallel_changes_since(previous) else {
                        ranges.push(start..*end);
                        continue;
                    };
                    let first = start.wrapping_add(delta);
                    let limit = first.saturating_add(*end - start);
                    for change in changes {
                        let lo = change.start.max(first);
                        let hi = change.end.min(limit);
                        if lo >= hi {
                            continue;
                        }
                        let begin = start + ((lo - first) & !(PAGE_SIZE - 1));
                        let stop = start + (hi - first).next_multiple_of(PAGE_SIZE);
                        ranges.push(begin..stop);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn contiguous_provider_runs_split_on_a_hole_and_merge_in_both_directions() {
        let mut runs = Runs::default();
        for n in (0..1024).rev() {
            assert_eq!(runs.replace(n * PAGE_SIZE, Some(7)), None);
        }
        assert_eq!(runs.0.len(), 1);
        assert_eq!(runs.replace(10 * PAGE_SIZE, None), Some(7));
        assert_eq!(runs.0.len(), 2);
        assert_eq!(runs.replace(10 * PAGE_SIZE, Some(9)), None);
        assert_eq!(runs.0.len(), 3);
        assert_eq!(runs.replace(10 * PAGE_SIZE, Some(7)), Some(9));
        assert_eq!(runs.0.get(&0), Some(&(1024 * PAGE_SIZE, 7)));
        assert_eq!(runs.0.len(), 1);
    }
}

// A sparse file fault retains the actual inode layout until a conflicting
// writer requests it. No task owns this registration. Intervals are reverse
// mappings for withdrawal only, never a second VA -> physical page index.
#[derive(Default)]
pub(super) struct FileMappings {
    files: Catalog<Index<Arc<FileAliases>>>,
    stops: Arc<crate::layout::Stops>,
    pending: Arc<Pending>,
}
struct FileAliases {
    lease: crate::layout::LayoutRead,
    listener: Arc<Listener>,
}

impl FileMappings {
    pub(super) fn admit(
        &self,
        mm: &crate::Mm,
        layout: &Arc<crate::layout::Layout>,
        events: &trames_shared::ChangeSource,
        base: u64,
        at: Option<u64>,
        inherited: bool,
    ) -> Result<(), crate::MemoryError> {
        self.admit_range(
            mm,
            layout,
            events,
            base..base + crate::PAGE_SIZE,
            at,
            inherited,
        )
    }
    pub(super) fn admit_range(
        &self,
        mm: &crate::Mm,
        layout: &Arc<crate::layout::Layout>,
        events: &trames_shared::ChangeSource,
        range: Range<u64>,
        at: Option<u64>,
        inherited: bool,
    ) -> Result<(), crate::MemoryError> {
        let base = range.start;
        let identity = layout.identity();
        // The root loan excludes removal. Other CPUs can publish a first
        // alias concurrently. Allocate and drop losing leases outside gates.
        let existing = self.files.inspect(|files| files.get(&identity).cloned());
        let file = if let Some(file) = existing {
            file
        } else {
            let owner = mm.service().ok_or(crate::MemoryError::Unmapped(base))?;
            let lease = layout
                .try_read_page(owner.clone(), base, at, inherited, self.stops.clone())
                .ok_or_else(|| layout.conflict(base, at))?;
            let candidate = Arc::new(FileAliases {
                lease,
                listener: Listener::register(&self.pending, identity, events),
            });
            self.files.edit(|files| {
                if let Some(file) = files.get(&identity) {
                    return file.clone();
                }
                files.insert(identity, candidate.clone());
                candidate.clone()
            })
        };
        if file
            .lease
            .admit_range(base, at, range.end - base, inherited)
        {
            Ok(())
        } else {
            Err(layout.conflict(base, at))
        }
    }

    pub(super) fn subscribe(
        &self,
        signal: &Arc<trames_shared::IoSignal>,
    ) -> trames_shared::IoSubscription {
        self.stops.subscribe(signal)
    }

    pub(super) fn pending(&self) -> bool {
        self.stops.pending()
    }
    pub(super) fn relocate(&self, identity: u64, va: Range<u64>, at: Option<u64>, dest: u64) {
        if let Some(file) = self.files.inspect(|files| files.get(&identity).cloned()) {
            file.lease.relocate(va, at, dest);
        }
    }

    pub(super) fn forget(
        &self,
        identity: u64,
        start: u64,
        end: u64,
        at: Option<u64>,
        active: bool,
    ) {
        let Some(file) = self.files.inspect(|files| files.get(&identity).cloned()) else {
            return;
        };
        if file.lease.forget(start..end, at, active) {
            drop(self.files.edit(|files| files.remove(&identity)));
        }
    }

    pub(super) fn published(&self, identity: u64) {
        if let Some(file) = self.files.inspect(|files| files.get(&identity).cloned()) {
            if file.lease.published() {
                drop(self.files.edit(|files| files.remove(&identity)));
            }
        }
    }

    // Quiescent publication and a real PTE change are different events.
    // Keep the old reverse mappings through failed operations and sync.
    pub(super) fn pause(&self, waits: Option<&mut Vec<Arc<crate::layout::Layout>>>) {
        self.stops.pause(waits);
    }
    pub(super) fn changed(&self) -> bool {
        !self.pending.inspect(BTreeMap::is_empty)
    }
    pub(super) fn withdraw(
        &self,
        anonymous: &crate::anonymous::Anonymous,
        ranges: &mut Vec<Range<u64>>,
    ) {
        for (key, changes) in take_pending(&self.pending) {
            let id = key.0;
            if let Some(file) = self
                .files
                .inspect(|files| files.get(&id).filter(|f| f.listener.key == key).cloned())
            {
                let (empty, revoked) = file
                    .lease
                    .withdraw(&changes, |ranges| anonymous.retire_invalidated(ranges));
                ranges.extend(revoked);
                if empty {
                    drop(self.files.edit(|files| files.remove(&id)));
                }
            }
        }
    }
}
