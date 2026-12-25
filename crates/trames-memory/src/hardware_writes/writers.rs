// SPDX-License-Identifier: GPL-3.0-or-later
use alloc::sync::{Arc, Weak};
use core::sync::atomic::{AtomicU64, AtomicU8, Ordering::Relaxed};
use trames_execution::memory::dirty::DirtyPages;
use trames_shared::{
    prelude::*,
    state::{Catalog, Slot},
};

/// One entry per writing address space, shared by all writable aliases of
/// these bytes. Only version observers and binding edits visit this list.
#[derive(Default)]
pub(crate) struct PageWriters(
    Slot<Owners>,
    core::sync::atomic::AtomicUsize,
    Option<Arc<dyn AsRef<PageWriters> + Send + Sync>>,
);
// Dirty-bit roots only need the clock and the alias count until a peer
// mm arrives. Conservative roots also need detached journal observations.
// Promotion is one-way so readers can safely pin the shared catalog.
#[derive(Default)]
struct Owners {
    retired: u64,
    live: Option<Writer>,
    shared: Option<Arc<Catalog<Writers>>>,
}

#[derive(Default, Clone)]
struct Writers {
    retired: u64,
    origins: Vec<Origin>,
}
// Only conservative (non-PTE) backends build this cache. The original
// backend lock excludes membership changes during publication. Concurrent
// publishers may race to validate, but never replay a different schema.
pub(super) struct Replay {
    pub(super) stamp: u64,
    pub(super) schema: (u64, u64),
    pub(super) words: Box<[(usize, u64)]>,
}
#[derive(Default)]
pub(super) struct Publication {
    pub(super) journal: Weak<DirtyPages>,
    pub(super) replay: Option<Arc<Replay>>,
}
#[derive(Default)]
pub(super) struct Clock {
    pub(super) sequence: AtomicU64,
    pub(super) entry: AtomicU8,
    pub(super) publication: Slot<Publication>,
}

#[derive(Clone)]
struct Writer {
    clock: Arc<Clock>,
    // When only one alias remains, recover its root without a per-page set.
    root_xor: usize,
    start: u64,
    aliases: usize,
}
impl Writer {
    fn new(clock: &Arc<Clock>, root: usize) -> Self {
        Self {
            clock: clock.clone(),
            start: clock.sequence.load(Relaxed),
            root_xor: root,
            aliases: 1,
        }
    }
    fn add(&mut self, root: usize) -> bool {
        self.aliases += 1;
        self.root_xor ^= root;
        self.aliases == 2
    }
    fn remove(&mut self, root: usize, retired: &mut u64) -> bool {
        self.aliases -= 1;
        self.root_xor ^= root;
        if self.aliases == 0 {
            *retired = retired.wrapping_add(self.delta());
        }
        self.aliases == 1
    }

    fn delta(&self) -> u64 {
        self.clock.sequence.load(Relaxed).wrapping_sub(self.start)
    }
    fn journal(&self) -> Option<Arc<DirtyPages>> {
        if self.aliases != 1 || self.root_xor == usize::MAX {
            return None;
        }
        let journal = self.clock.publication.with(|p| p.journal.upgrade())?;
        (self.root_xor / 64 < journal.word_count() && journal.armed(self.root_xor))
            .then_some(journal)
    }
}

// A dirty store can outlive the binding that allowed it.
// Fold the version into retired immediately, but leave a weak observation
// for the store if it has not yet been published to its provider.
#[derive(Clone)]
enum Origin {
    Live(Writer),
    Detached {
        journal: Weak<DirtyPages>,
        root: usize,
        round: u64,
    },
}

impl Origin {
    fn pending(&self) -> bool {
        match self {
            Self::Live(writer) => writer.journal().is_some(),
            Self::Detached {
                journal,
                root,
                round,
            } => journal
                .upgrade()
                .is_some_and(|pages| pages.still_armed(*root, *round)),
        }
    }
}
impl Writers {
    fn changing(&mut self, clock: &Arc<Clock>) -> Option<usize> {
        self.origins
            .retain(|entry| matches!(entry, Origin::Live(_)) || entry.pending());
        self.origins
            .iter()
            .position(|entry| matches!(entry, Origin::Live(w) if Arc::ptr_eq(&w.clock,clock)))
    }

    // The single root can no longer be recovered by XOR after the next
    // edit. Preserve its observation before removing it or adding an alias.
    fn changing_root(&mut self, index: usize, conservative: bool) -> &mut Writer {
        if conservative {
            let Origin::Live(writer) = &self.origins[index] else {
                unreachable!()
            };
            if let Some(journal) = writer.journal() {
                let root = writer.root_xor;
                if !self.origins.iter().any(|origin| {
                    matches!(origin,
                        Origin::Detached { journal: old, root: other, .. }
                        if *other == root && old.as_ptr() == Arc::as_ptr(&journal)
                    )
                }) {
                    self.origins.push(Origin::Detached {
                        journal: Arc::downgrade(&journal),
                        root,
                        round: journal.grant_round(),
                    });
                }
            }
        }
        let Origin::Live(writer) = &mut self.origins[index] else {
            unreachable!()
        };
        writer
    }
}
impl PageWriters {
    pub(crate) fn watch(parent: &Arc<impl AsRef<PageWriters> + Send + Sync + 'static>) -> Self {
        Self(Default::default(), Default::default(), Some(parent.clone()))
    }

    /// True only when this writer has just acquired a second grant.
    pub(super) fn bind(&self, clock: &Arc<Clock>, root: usize, conservative: bool) -> bool {
        let fast = self.0.with(|owners| {
            if let Some(shared) = &owners.shared {
                return Err(Some(shared.clone()));
            }
            if conservative {
                return Err(None);
            }
            match &mut owners.live {
                Some(w) if Arc::ptr_eq(&w.clock, clock) => Ok(w.add(root)),
                Some(_) => Err(None),
                None => {
                    owners.live = Some(Writer::new(clock, root));
                    Ok(false)
                }
            }
        });
        let shared = match fast {
            Ok(aliased) => return aliased,
            Err(Some(catalog)) => catalog,
            Err(None) => self.promote(),
        };
        shared.edit(|writers| {
            if let Some(index) = writers.changing(clock) {
                writers.changing_root(index, conservative).add(root)
            } else {
                writers.origins.push(Origin::Live(Writer::new(clock, root)));
                false
            }
        })
    }
    fn promote(&self) -> Arc<Catalog<Writers>> {
        let mut prepared = Arc::new(Catalog::new(Writers {
            retired: 0,
            origins: Vec::with_capacity(2),
        }));
        self.0.with(|owners| {
            if let Some(shared) = &owners.shared {
                return shared.clone();
            }
            // Move the current state under its gate, including any intervening
            // bind/retire. No allocation or last-owner drop in this section.
            let writers = Arc::get_mut(&mut prepared)
                .unwrap()
                .get_unique_mut()
                .unwrap();
            writers.retired = owners.retired;
            if let Some(w) = owners.live.take() {
                writers.origins.push(Origin::Live(w));
            }
            owners.shared = Some(prepared.clone());
            prepared.clone()
        })
    }
    /// True only on the transition back to a single grant.
    pub(super) fn unbind(&self, clock: &Arc<Clock>, root: usize, conservative: bool) -> bool {
        let mut removed = None;
        let shared = match self.0.with(|owners| {
            if let Some(shared) = &owners.shared {
                return Err(shared.clone());
            }
            let w = owners.live.as_mut().expect("registered writer");
            debug_assert!(!conservative && Arc::ptr_eq(&w.clock, clock));
            let single = w.remove(root, &mut owners.retired);
            if w.aliases == 0 {
                removed = owners.live.take();
            }
            Ok(single)
        }) {
            Ok(single) => return single,
            Err(shared) => shared,
        };
        shared.edit(|writers| {
            let index = writers.changing(clock).expect("registered writer");
            let mut retired = writers.retired;
            let w = writers.changing_root(index, conservative);
            let single = w.remove(root, &mut retired);
            if w.aliases == 0 {
                writers.retired = retired;
                writers.origins.swap_remove(index);
            }
            single
        })
    }
    /// smaps can be queried through another mm sharing the same physical
    /// page. Each unique grant lives in the originating mm's journal.
    pub(crate) fn enqueue(&self) {
        self.1.fetch_add(1, Relaxed);
    }
    pub(crate) fn dequeue(&self) -> bool {
        self.1.fetch_sub(1, Relaxed) > 1
    }
    pub(crate) fn pending(&self) -> bool {
        self.1.load(Relaxed) != 0
            || self
                .0
                .with(|owners| owners.shared.clone())
                .is_some_and(|shared| {
                    shared.inspect(|writers| writers.origins.iter().any(Origin::pending))
                })
    }
    pub(crate) fn revision(&self) -> u64 {
        self.local_revision().wrapping_add(
            self.2
                .as_ref()
                .map_or(0, |set| set.as_ref().as_ref().local_revision()),
        )
    }
    fn local_revision(&self) -> u64 {
        let shared = match self.0.with(|owners| match &owners.shared {
            Some(shared) => Err(shared.clone()),
            None => Ok(owners
                .retired
                .wrapping_add(owners.live.as_ref().map_or(0, Writer::delta))),
        }) {
            Ok(version) => return version,
            Err(shared) => shared,
        };
        shared.inspect(|writers| {
            writers
                .origins
                .iter()
                .fold(writers.retired, |v, entry| match entry {
                    Origin::Live(w) => v.wrapping_add(w.delta()),
                    Origin::Detached { .. } => v,
                })
        })
    }
}

impl core::fmt::Debug for PageWriters {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("PageWriters").finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn inline_aliases_retire_once_and_promote_without_resetting_versions() {
        let pages = PageWriters::default();
        let a = Arc::new(Clock::default());
        let b = Arc::new(Clock::default());
        assert!(!pages.bind(&a, 4, false));
        a.sequence.store(3, Relaxed);
        assert!(pages.bind(&a, 7, false));
        assert!(!pages.bind(&a, 9, false));
        assert!(!pages.unbind(&a, 7, false));
        assert!(pages.unbind(&a, 9, false));
        assert!(!pages.unbind(&a, 4, false));
        assert_eq!(pages.revision(), 3);
        a.sequence.store(17, Relaxed);
        assert!(!pages.bind(&a, 11, false));
        a.sequence.store(19, Relaxed);
        assert!(pages.0.with(|s| s.shared.is_none()));
        assert!(!pages.bind(&b, 11, true));
        assert_eq!(pages.revision(), 5);
        b.sequence.store(4, Relaxed);
        assert!(pages.bind(&a, 12, false));
        assert!(pages.unbind(&a, 11, false));
        assert!(!pages.unbind(&b, 11, true));
        b.sequence.store(8, Relaxed);
        a.sequence.store(20, Relaxed);
        assert!(!pages.unbind(&a, 12, false));
        assert_eq!(pages.revision(), 10);
        assert_eq!(Arc::strong_count(&a), 1);
        assert_eq!(Arc::strong_count(&b), 1);
    }
}
