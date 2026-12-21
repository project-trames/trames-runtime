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
pub(crate) struct PageWriters(Catalog<Writers>, core::sync::atomic::AtomicUsize);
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
    /// True only when this writer has just acquired a second grant.
    pub(super) fn bind(&self, clock: &Arc<Clock>, root: usize, conservative: bool) -> bool {
        self.0.edit(|writers| {
            if let Some(index) = writers.changing(clock) {
                let w = writers.changing_root(index, conservative);
                w.aliases += 1;
                w.root_xor ^= root;
                w.aliases == 2
            } else {
                // A single writing mm covers all its aliases. Do not
                // provision a vector of unused peer roots on every page.
                if writers.origins.is_empty() {
                    writers.origins.reserve_exact(1);
                }
                writers.origins.push(Origin::Live(Writer {
                    clock: clock.clone(),
                    start: clock.sequence.load(Relaxed),
                    root_xor: root,
                    aliases: 1,
                }));
                false
            }
        })
    }
    /// True only on the transition back to a single grant.
    pub(super) fn unbind(&self, clock: &Arc<Clock>, root: usize, conservative: bool) -> bool {
        self.0.edit(|writers| {
            let index = writers.changing(clock).expect("registered writer");
            let w = writers.changing_root(index, conservative);
            w.aliases -= 1;
            w.root_xor ^= root;
            if w.aliases == 0 {
                let delta = w.delta();
                writers.retired = writers.retired.wrapping_add(delta);
                writers.origins.swap_remove(index);
                false
            } else {
                w.aliases == 1
            }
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
                .inspect(|writers| writers.origins.iter().any(Origin::pending))
    }
    pub(crate) fn revision(&self) -> u64 {
        self.0.inspect(|writers| {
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
