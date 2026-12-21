// SPDX-License-Identifier: GPL-3.0-or-later
//! Invalidation follows contiguous file mappings. This has no PFN, byte
//! pointer, permissions cache or page table. Only the structural mm owner
//! visits it, before returning to user execution after a file event.
use crate::{Page, PAGE_SIZE};
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::ops::Range;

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

/// Only domains that actually need joined publication are shared
/// with the dispatch queue. Neither a service reference to Mm nor an
/// installed translation borrows the structural provider index.
pub(super) type Domains = Option<Arc<BTreeMap<(u8, u64), usize>>>;
#[derive(Default)]
pub(super) struct Providers {
    pub(super) domains: Domains,
    runs: Runs<Provider>,
    // The registration belongs to the original explicit slots. Replacing
    // a sparse root or withdrawing a reader does not replace those slots.
    // Zero is a valid first revision for a purely anonymous mm.
    revision: Option<u64>,
    unversioned: usize,
}
impl Providers {
    pub(super) fn registered(&self) -> bool {
        self.revision.is_some()
    }
    pub(super) fn update(&mut self, base: u64, slot: Option<&Page>) {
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
        let unknown =
            |p: Option<Provider>| usize::from(p.is_some_and(|p| p.watch == Watch::Unknown));
        self.unversioned += unknown(next);
        let old = self.runs.replace(base, next);
        self.unversioned -= unknown(old);
        let previous = old.and_then(|p| p.coupled);
        let current = next.and_then(|p| p.coupled);
        if previous == current {
            return;
        }
        if let Some(domain) = previous {
            let domains = Arc::make_mut(self.domains.as_mut().expect("coupled provider"));
            let count = domains.get_mut(&domain).expect("registered domain");
            *count -= 1;
            if *count == 0 {
                domains.remove(&domain);
            }
            if domains.is_empty() {
                self.domains = None;
            }
        }
        if let Some(domain) = current {
            *Arc::make_mut(self.domains.get_or_insert_with(Default::default))
                .entry(domain)
                .or_default() += 1;
        }
    }
    pub(super) fn due(&self, revision: u64) -> bool {
        self.unversioned != 0 || (!self.runs.0.is_empty() && self.revision != Some(revision))
    }
    pub(super) fn advance(&mut self, revision: u64) {
        self.revision = Some(revision);
    }

    // Updates to the actual slots have already split or removed the
    // corresponding runs. The first slot is therefore a live representative.
    pub(super) fn changes<'a>(
        &mut self,
        page: impl Fn(u64) -> &'a Page,
        changed: &mut BTreeSet<u64>,
        ranges: &mut Vec<Range<u64>>,
    ) {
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
