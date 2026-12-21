// SPDX-License-Identifier: GPL-3.0-or-later
//! Structural admission for one original mapped backing, not guest byte access.
//! A publication lease lives until both its original mm commit and all retained
//! Views have returned. Pending mutations exclude new publications; existing
//! readers are asked to quiesce on their ordinary executor readiness.
use crate::MemoryReport;
use alloc::{collections::BTreeMap, sync::Arc};
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use trames_shared::prelude::*;
use trames_shared::{intervals::Index, state::Catalog};
use trames_shared::{IoSignal, IoSubscription, Readiness};

// Fast-path count of active LayoutWrite instances across the runtime.
// When zero, no Layout can have `pending == true`, so Publication::pending()
// completes in one load instead of scanning every mapped file lease.
static PENDING_WRITERS: AtomicUsize = AtomicUsize::new(0);

pub struct Layout {
    identity: u64,
    state: Catalog<State>,
    pending: AtomicBool,
    changed: Arc<Readiness>,
    stop: Arc<Readiness>,
}
#[derive(Clone, Default)]
struct State {
    next: u64,
    // The last lease unregisters by id. The report holds a weak mm
    // owner and does not retain the lease itself.
    readers: Index<MemoryReport>,
    writers: usize,
    active: bool,
}
struct Reader {
    layout: Arc<Layout>,
    id: u64,
}
#[derive(Clone)]
pub struct LayoutRead(Arc<Reader>);
pub struct LayoutWrite {
    layout: Arc<Layout>,
    entered: bool,
}
/// The accepted mutation owns this token through native completion. Moving the
/// operation to the disk pool does not release publication exclusion early.
pub struct LayoutExclusive(LayoutWrite);

/// The original mm retains one publication until dirty-byte commit. Each View
/// holds the same publication across cloning and cache-generation replacement.
/// It contains backing-level leases only; ordinary translations do not use it.
#[derive(Default)]
pub(crate) struct Publication {
    pub(crate) leases: BTreeMap<u64, LayoutRead>,
}
impl Publication {
    pub(crate) fn pending(&self) -> bool {
        if PENDING_WRITERS.load(Ordering::Relaxed) == 0 {
            return false;
        }
        self.leases.values().any(LayoutRead::pending)
    }
    pub(crate) fn subscribe(&self, signal: &Arc<IoSignal>) -> Vec<IoSubscription> {
        self.leases
            .values()
            .map(|lease| lease.subscribe_stop(signal))
            .collect()
    }
}

impl Default for Layout {
    fn default() -> Self {
        Self {
            identity: crate::new_backing_identity(),
            state: Catalog::default(),
            pending: AtomicBool::new(false),
            changed: Arc::default(),
            stop: Arc::default(),
        }
    }
}
impl Layout {
    pub fn identity(&self) -> u64 {
        self.identity
    }
    pub fn pending(&self) -> bool {
        // This is only a quiescence hint for existing readers. New readers
        // and actual mutation admission still check the original object lock.
        // No guest-byte ordering is provided or needed by this metadata flag.
        self.pending.load(Ordering::Relaxed)
    }
    pub fn subscribe(&self, signal: &Arc<IoSignal>) -> IoSubscription {
        self.changed.subscribe(signal)
    }
    pub fn try_read(self: &Arc<Self>, owner: MemoryReport) -> Option<LayoutRead> {
        let id = self.state.edit(|state| {
            if state.writers != 0 {
                return None;
            }
            let id = state.next;
            state.next = id.wrapping_add(1);
            state.readers.insert(id, owner.clone());
            Some(id)
        })?;
        Some(LayoutRead(Arc::new(Reader {
            layout: self.clone(),
            id,
        })))
    }
    pub fn write(self: &Arc<Self>) -> LayoutWrite {
        PENDING_WRITERS.fetch_add(1, Ordering::Relaxed);
        self.state.edit_and_publish(
            |state| state.writers += 1,
            |_| self.pending.store(true, Ordering::Relaxed),
        );
        self.stop.notify_atomic();
        LayoutWrite {
            layout: self.clone(),
            entered: false,
        }
    }
    /// Stable original mm identities, including cold owners and retained old
    /// generations. No task table, PID lookup or byte operation runs here.
    pub fn readers(&self) -> Vec<MemoryReport> {
        let readers = self.state.inspect(|s| s.readers.clone());
        let mut owners = Vec::<MemoryReport>::new();
        for (_, reader) in &readers {
            if !owners.iter().any(|owner| owner.same_resource(reader)) {
                owners.push(reader.clone());
            }
        }
        owners
    }
}
impl LayoutRead {
    pub fn identity(&self) -> u64 {
        self.0.layout.identity()
    }
    pub fn pending(&self) -> bool {
        self.0.layout.pending()
    }
    pub fn subscribe_stop(&self, signal: &Arc<IoSignal>) -> IoSubscription {
        let subscription = self.0.layout.stop.subscribe(signal);
        if self.pending() {
            signal.notify();
        }
        subscription
    }
}
impl Drop for Reader {
    fn drop(&mut self) {
        let (ready, owner) = self.layout.state.edit(|state| {
            let owner = state
                .readers
                .remove(&self.id)
                .expect("registered layout reader");
            (state.readers.is_empty() && state.writers != 0, owner)
        });
        drop(owner);
        if ready {
            self.layout.changed.notify_atomic();
        }
    }
}
impl LayoutWrite {
    pub fn layout(&self) -> &Arc<Layout> {
        &self.layout
    }
    pub fn ready(&self) -> bool {
        self.layout
            .state
            .inspect(|state| !state.active && state.readers.is_empty())
    }
    pub fn try_enter(mut self) -> Result<LayoutExclusive, Self> {
        self.entered = self.layout.state.edit(|state| {
            if state.active || !state.readers.is_empty() {
                return false;
            }
            state.active = true;
            true
        });
        if self.entered {
            Ok(LayoutExclusive(self))
        } else {
            Err(self)
        }
    }
}
impl LayoutExclusive {
    pub fn layout(&self) -> &Arc<Layout> {
        self.0.layout()
    }
}
impl Drop for LayoutWrite {
    fn drop(&mut self) {
        // A non-cloneable token owns exactly one pending mutation.
        // Cancelling a waiter cannot release a different token's exclusion.
        self.layout.state.edit_and_publish(
            |state| {
                state.writers -= 1;
                if self.entered {
                    state.active = false;
                }
            },
            |state| {
                self.layout
                    .pending
                    .store(state.writers != 0, Ordering::Relaxed)
            },
        );
        PENDING_WRITERS.fetch_sub(1, Ordering::Relaxed);
        self.layout.changed.notify_atomic();
    }
}

/// Original VMA owners for providers whose layout can be changed by
/// truncation. A read lease is shared by all aliases of one file. Update
/// by the exact edits even when an earlier attempt had to suspend.
#[derive(Default)]
pub(super) struct Inventory {
    aliases: crate::providers::Runs<u64>,
    files: BTreeMap<u64, (Arc<Layout>, usize)>,
}
impl Inventory {
    pub(super) fn is_empty(&self) -> bool {
        self.files.is_empty()
    }
    pub(super) fn reset(&mut self) {
        self.aliases.clear();
        self.files.clear();
    }
    pub(super) fn entries(&self) -> impl Iterator<Item = (u64, &Arc<Layout>)> {
        self.files.iter().map(|(&id, (layout, _))| (id, layout))
    }
    pub(super) fn update(&mut self, base: u64, page: Option<&crate::Page>) {
        let layout = page
            .and_then(|p| p.backing.as_ref())
            .and_then(|b| b.object.layout());
        let next = layout.as_ref().map(|l| l.identity());
        let old = self.aliases.replace(base, next);
        if old == next {
            return;
        }
        if let Some(old) = old {
            let entry = self.files.get_mut(&old).expect("live layout alias");
            entry.1 -= 1;
            if entry.1 == 0 {
                self.files.remove(&old);
            }
        }
        if let Some(layout) = layout {
            let id = layout.identity();
            self.files.entry(id).or_insert((layout, 0)).1 += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Memory, Permissions};
    use core::time::Duration;
    use std::sync::mpsc;
    use trames_shared::IoWake;
    struct Wake(mpsc::Sender<()>);
    impl IoWake for Wake {
        fn wake_io(&self, _: &Arc<IoSignal>) {
            self.0.send(()).unwrap();
        }
    }
    fn wake() -> (Arc<dyn IoWake>, Arc<IoSignal>, mpsc::Receiver<()>) {
        let (send, receive) = mpsc::channel();
        let target: Arc<dyn IoWake> = Arc::new(Wake(send));
        let signal = IoSignal::new(0, Arc::downgrade(&target));
        (target, signal, receive)
    }
    #[test]
    fn original_publications_and_retained_generations_delay_only_their_backing() {
        let mut memory = Memory::default();
        memory
            .map(0x1000, crate::PAGE_SIZE, Permissions::RW)
            .unwrap();
        let owner = memory.memory_report();
        let layout = Arc::new(Layout::default());
        let unrelated = Arc::new(Layout::default());
        let publication = layout.try_read(owner.clone()).unwrap();
        let view = publication.clone();
        let (_target, stop, receive) = wake();
        let _subscription = view.subscribe_stop(&stop);
        let writer = layout.write();
        receive.recv_timeout(Duration::from_secs(1)).unwrap();
        assert!(layout.try_read(owner.clone()).is_none());
        assert!(unrelated.try_read(owner.clone()).is_some());
        assert!(!writer.ready());
        assert_eq!(layout.readers().len(), 1);
        assert!(layout.readers()[0].same_resource(&owner));
        drop(view);
        assert!(
            !writer.ready(),
            "mm must commit before releasing its publication"
        );
        let (_target, changed, receive) = wake();
        let _subscription = layout.subscribe(&changed);
        drop(publication);
        receive.recv_timeout(Duration::from_secs(1)).unwrap();
        let exclusive = writer.try_enter().ok().unwrap();
        assert!(layout.try_read(owner.clone()).is_none());
        drop(exclusive);
        assert!(layout.try_read(owner).is_some());
    }
    #[test]
    fn cancellation_and_overlapping_writers_keep_original_exclusion_and_wakeups() {
        let memory = Memory::default();
        let owner = memory.memory_report();
        let layout = Arc::new(Layout::default());
        let first = layout.write().try_enter().ok().unwrap();
        let second = layout.write();
        let second = second.try_enter().err().unwrap();
        let (_target, signal, receive) = wake();
        let _subscription = layout.subscribe(&signal);
        drop(first);
        receive.recv_timeout(Duration::from_secs(1)).unwrap();
        assert!(
            layout.try_read(owner.clone()).is_none(),
            "another accepted mutation remains"
        );
        assert!(second.ready());
        signal.reset();
        drop(second);
        receive.recv_timeout(Duration::from_secs(1)).unwrap();
        assert!(layout.try_read(owner).is_some());
    }
}
