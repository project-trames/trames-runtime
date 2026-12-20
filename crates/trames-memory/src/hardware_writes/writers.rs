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
pub(crate) struct PageWriters(Catalog<Writers>);
#[derive(Default, Clone)]
struct Writers {
    retired: u64,
    live: Vec<Writer>,
}
// Only conservative (non-PTE) backends build this cache. The original
// backend lock excludes membership changes during publication. Concurrent
// publishers may race to validate, but never replay a different schema.
pub(super) struct Replay {
    pub(super) stamp: u64,
    pub(super) schema: (u64, u64),
    pub(super) journal: Weak<DirtyPages>,
    pub(super) words: Box<[(usize, u64)]>,
}
#[derive(Default)]
pub(super) struct Clock {
    pub(super) sequence: AtomicU64,
    pub(super) entry: AtomicU8,
    pub(super) replay: Slot<Option<Arc<Replay>>>,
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
}
impl PageWriters {
    pub(super) fn bind(&self, clock: &Arc<Clock>, root: usize) {
        self.0.edit(|writers| {
            if let Some(w) = writers
                .live
                .iter_mut()
                .find(|w| Arc::ptr_eq(&w.clock, clock))
            {
                w.aliases += 1;
                w.root_xor ^= root;
            } else {
                writers.live.push(Writer {
                    clock: clock.clone(),
                    start: clock.sequence.load(Relaxed),
                    root_xor: root,
                    aliases: 1,
                });
            }
        });
    }
    pub(super) fn unbind(&self, clock: &Arc<Clock>, root: usize) {
        self.0.edit(|writers| {
            let i = writers
                .live
                .iter()
                .position(|w| Arc::ptr_eq(&w.clock, clock))
                .expect("registered writer");
            writers.live[i].aliases -= 1;
            writers.live[i].root_xor ^= root;
            if writers.live[i].aliases == 0 {
                let w = writers.live.swap_remove(i);
                writers.retired = writers.retired.wrapping_add(w.delta());
            }
        });
    }
    /// smaps can be queried through another mm sharing the same physical
    /// page. A packed replay updates only the originating mm's journal.
    pub(crate) fn pending(&self) -> bool {
        self.0.inspect(|writers| {
            writers.live.iter().any(|writer| {
                if writer.aliases != 1 {
                    return false;
                }
                let replay = writer.clock.replay.load();
                replay
                    .as_ref()
                    .and_then(|r| r.journal.upgrade())
                    .is_some_and(|journal| {
                        writer.root_xor / 64 < journal.word_count()
                            && journal.armed(writer.root_xor)
                    })
            })
        })
    }
    pub(crate) fn revision(&self) -> u64 {
        self.0.inspect(|writers| {
            writers
                .live
                .iter()
                .fold(writers.retired, |v, w| v.wrapping_add(w.delta()))
        })
    }
}

impl core::fmt::Debug for PageWriters {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("PageWriters").finish_non_exhaustive()
    }
}
