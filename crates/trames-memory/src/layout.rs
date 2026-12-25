// SPDX-License-Identifier: GPL-3.0-or-later
//! Structural admission for one original mapped backing, not guest byte access.
//! A publication lease lives until both its original mm commit and all retained
//! Views have returned. Pending mutations exclude new publications; existing
//! readers are asked to quiesce on their ordinary executor readiness.
use crate::{MemoryReport, PAGE_SIZE};
use core::ops::Range;
mod aliases;
use aliases::Aliases;
use alloc::{collections::BTreeMap, sync::Arc};
use core::sync::atomic::{AtomicBool, Ordering};
use trames_shared::prelude::*;
use trames_shared::{intervals::Index, state::Catalog};
use trames_shared::{IoSignal, IoSubscription, Readiness};

mod stops;
pub(super) use stops::Stops;

pub struct Layout {
    identity: u64,
    state: Catalog<State>,
    pending: AtomicBool,
    changed: Arc<Readiness>,
}
#[derive(Clone, Default)]
struct State {
    next: u64,
    // The last lease unregisters by id. The report holds a weak mm
    // owner and does not retain the lease itself.
    readers: Index<Registration>,
    writers: Index<Range<u64>>,
    active: bool,
}
#[derive(Clone)]
struct Registration {
    owner: MemoryReport,
    stop: Arc<Stops>,
    // None is the original whole-file lease of a software projection.
    aliases: Option<Aliases>,
    // Quiescing an mm permits the I/O operation, not a PTE revocation.
    // Actual address changes are reported by the provider separately.
    parked: bool,
}
impl Registration {
    fn conflicts(&self, bytes: &Range<u64>) -> bool {
        self.aliases
            .as_ref()
            .is_none_or(|aliases| aliases.intersects(bytes))
    }
}
impl State {
    fn blocked(&self, offset: Option<u64>) -> bool {
        self.blocked_range(offset, PAGE_SIZE)
    }
    fn blocked_range(&self, offset: Option<u64>, len: u64) -> bool {
        self.writers.values().any(|bytes| {
            offset.is_none_or(|pos| pos < bytes.end && bytes.start < pos.saturating_add(len))
        })
    }
    fn ready(&self, bytes: &Range<u64>) -> bool {
        !self.active
            && !self
                .readers
                .values()
                .any(|r| !r.parked && r.conflicts(bytes))
    }
}
struct Reader {
    stop: Arc<Stops>,
    layout: Arc<Layout>,
    id: u64,
}
#[derive(Clone)]
pub struct LayoutRead(Arc<Reader>);
pub struct LayoutWrite {
    layout: Arc<Layout>,
    id: u64,
    bytes: Range<u64>,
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
    pub(super) stops: Arc<Stops>,
}
impl Publication {
    pub(crate) fn pending(&self) -> bool {
        self.stops.pending()
    }
    pub(crate) fn subscribe(&self, signal: &Arc<IoSignal>) -> Vec<IoSubscription> {
        vec![self.stops.subscribe(signal)]
    }
}

// A cold fault which races a real layout mutation sleeps on that
// inode. It does not ask the original mm to build a software descriptor.
struct Conflict {
    layout: Arc<Layout>,
    at: Option<u64>,
}
impl trames_shared::ResourceWait for Conflict {
    fn event_only(&self) -> bool {
        true
    }
    fn ready(&self) -> bool {
        !self.layout.state.inspect(|s| s.blocked(self.at))
    }
    fn subscribe(&self, signal: &Arc<IoSignal>) -> Vec<IoSubscription> {
        vec![self.layout.subscribe(signal)]
    }
}

impl Default for Layout {
    fn default() -> Self {
        Self {
            identity: crate::new_backing_identity(),
            state: Catalog::default(),
            pending: AtomicBool::new(false),
            changed: Arc::default(),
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
    /// A checked mmap plan owns its file across a conflicting layout
    /// writer. Only the caller sleeps and no provisional lease is retained.
    pub fn wait_for_reader(self: &Arc<Self>) -> Arc<crate::PageWait> {
        crate::PageWait::resource(Arc::new(Conflict {
            layout: self.clone(),
            at: None,
        }))
    }
    pub fn try_read(self: &Arc<Self>, owner: MemoryReport) -> Option<LayoutRead> {
        self.try_read_for(owner, Arc::default())
    }
    pub(super) fn try_read_for(
        self: &Arc<Self>,
        owner: MemoryReport,
        stop: Arc<Stops>,
    ) -> Option<LayoutRead> {
        self.register(owner, None, false, stop)
    }
    pub(super) fn try_read_page(
        self: &Arc<Self>,
        owner: MemoryReport,
        va: u64,
        at: Option<u64>,
        inherited: bool,
        stop: Arc<Stops>,
    ) -> Option<LayoutRead> {
        self.register(owner, Some((va, at)), inherited, stop)
    }
    pub(super) fn conflict(self: &Arc<Self>, va: u64, at: Option<u64>) -> crate::MemoryError {
        crate::PageWait::resource(Arc::new(Conflict {
            layout: self.clone(),
            at,
        }))
        .fault(va)
    }
    fn register(
        self: &Arc<Self>,
        owner: MemoryReport,
        page: Option<(u64, Option<u64>)>,
        inherited: bool,
        stop: Arc<Stops>,
    ) -> Option<LayoutRead> {
        // Reader ids key all files in one mm, independent of writer ids.
        let id = crate::new_backing_identity();
        let blocked = self.state.edit(|state| {
            let blocked = state.blocked(page.and_then(|p| p.1));
            if blocked && !inherited {
                return None;
            }
            let aliases = page.map(|(va, at)| {
                let mut runs = Aliases::default();
                runs.add(va, at);
                runs
            });
            state.readers.insert(
                id,
                Registration {
                    owner: owner.clone(),
                    stop: stop.clone(),
                    aliases,
                    parked: blocked,
                },
            );
            Some(blocked)
        })?;
        if blocked {
            stop.request(self, id);
        }
        Some(LayoutRead(Arc::new(Reader {
            layout: self.clone(),
            id,
            stop,
        })))
    }
    pub fn write(self: &Arc<Self>) -> LayoutWrite {
        self.write_range(0..u64::MAX)
    }
    // The accepted command owns its precise mutation footprint through
    // asynchronous completion. Entry and first fault share this one order.
    pub fn write_range(self: &Arc<Self>, bytes: Range<u64>) -> LayoutWrite {
        let (id, readers) = self.state.edit_and_publish(
            |state| {
                let id = state.next;
                state.next = id.wrapping_add(1);
                state.writers.insert(id, bytes.clone());
                (id, state.readers.clone())
            },
            |_| self.pending.store(true, Ordering::Relaxed),
        );
        for (&reader_id, reader) in &readers {
            if reader.conflicts(&bytes) {
                reader.stop.request(self, reader_id);
            }
        }
        LayoutWrite {
            layout: self.clone(),
            bytes,
            id,
            entered: false,
        }
    }
    fn reader_pending(&self, id: u64) -> bool {
        self.pending()
            && self.state.inspect(|state| {
                state.readers.get(&id).is_some_and(|reader| {
                    state.writers.values().any(|bytes| reader.conflicts(bytes))
                })
            })
    }
    fn pause_reader(&self, id: u64) -> bool {
        if !self.pending() {
            return false;
        }
        let (blocked, notify) = self.state.edit(|s| {
            let Some(reader) = s.readers.get_mut(&id) else {
                return (false, false);
            };
            let blocked = s.writers.values().any(|bytes| reader.conflicts(bytes));
            let notify = blocked && !reader.parked;
            reader.parked = blocked;
            (blocked, notify)
        });
        if notify {
            self.changed.notify_atomic();
        }
        blocked
    }
    pub fn readers(&self) -> Vec<MemoryReport> {
        self.readers_in(&(0..u64::MAX))
    }
    fn readers_in(&self, bytes: &Range<u64>) -> Vec<MemoryReport> {
        let readers = self.state.inspect(|s| s.readers.clone());
        let mut owners = Vec::<MemoryReport>::new();
        for reader in readers.values().filter(|r| !r.parked && r.conflicts(bytes)) {
            if !owners
                .iter()
                .any(|owner| owner.same_resource(&reader.owner))
            {
                owners.push(reader.owner.clone());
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
        self.0.layout.reader_pending(self.0.id)
    }
    pub fn subscribe_stop(&self, signal: &Arc<IoSignal>) -> IoSubscription {
        self.0.stop.subscribe(signal)
    }
    #[cfg(test)]
    pub(super) fn admit(&self, va: u64, at: Option<u64>, inherited: bool) -> bool {
        self.admit_range(va, at, PAGE_SIZE, inherited)
    }
    pub(super) fn admit_range(&self, va: u64, at: Option<u64>, len: u64, inherited: bool) -> bool {
        let layout = &self.0.layout;
        // Only the uncontended, writer-free case can extend a run in
        // place. The normal transaction below arbitrates pending writers,
        // inherited stops, and retained snapshots.
        #[cfg(target_os = "none")]
        if let Some(offset) = at {
            if layout
                .state
                .try_edit_unique(|s| {
                    if !s.writers.is_empty() {
                        return None;
                    }
                    s.readers
                        .get_unique_mut(&self.0.id)?
                        .aliases
                        .as_mut()?
                        .extend(va, offset, len)
                        .then_some(())
                })
                .is_some()
            {
                return true;
            }
        }
        if layout.state.inspect(|s| {
            s.readers[&self.0.id]
                .aliases
                .as_ref()
                .unwrap()
                .covers_range(va, at, len)
        }) {
            // A prior reader already excludes the writer. It will retire
            // this alias at the same publication boundary as its peer.
            return true;
        }
        let blocked = layout.state.edit(|state| {
            let blocked = state.blocked_range(at, len);
            if blocked && !inherited {
                return None;
            }
            let reader = state.readers.get_mut(&self.0.id).unwrap();
            // Only registration or a completed quiescence can park a
            // reader. A new inherited alias must not release its peers.
            reader.aliases.as_mut().unwrap().add_range(va, at, len);
            Some(blocked)
        });
        if blocked == Some(true) {
            self.0.stop.request(layout, self.0.id);
        }
        blocked.is_some()
    }
    pub(super) fn relocate(&self, va: Range<u64>, at: Option<u64>, dest: u64) {
        self.0.layout.state.edit(|s| {
            let reader = s.readers.get_mut(&self.0.id).unwrap();
            reader
                .aliases
                .as_mut()
                .unwrap()
                .relocate(va.clone(), at, dest);
        });
    }
    pub(super) fn forget(&self, va: Range<u64>, at: Option<u64>, active: bool) -> bool {
        self.release(|runs| runs.forget(va.clone(), at, active))
    }
    pub(super) fn published(&self) -> bool {
        self.release(Aliases::published)
    }
    fn release(&self, update: impl Fn(&mut Aliases)) -> bool {
        let (empty, waiting) = self.0.layout.state.edit(|s| {
            let reader = s.readers.get_mut(&self.0.id).unwrap();
            let runs = reader.aliases.as_mut().unwrap();
            update(runs);
            let empty = runs.empty();
            if reader.parked && !s.writers.values().any(|b| reader.conflicts(b)) {
                reader.parked = false;
            }
            (empty, !s.writers.is_empty())
        });
        if waiting {
            self.0.layout.changed.notify_atomic();
        }
        empty
    }
    // Only called when the mm is quiescent and old writes are published.
    // Record the ranges before releasing the registration. Remaining aliases
    // never lose admission, including between this call and the next fault.
    pub(super) fn withdraw(
        &self,
        changes: &trames_shared::intervals::Ranges,
        retain: impl FnOnce(&[Range<u64>]) -> Vec<(u64, Option<u64>)>,
    ) -> (bool, Vec<Range<u64>>) {
        // The quiescent mm is the only editor of its own alias set.
        // Writers can park or release concurrently. Keep the old spans
        // visible until the final set (including surviving COWs) is ready.
        let state = &self.0.layout.state;
        let mut runs = state.inspect(|s| s.readers[&self.0.id].aliases.clone().unwrap());
        let mut ranges = Vec::new();
        for (&start, &end) in changes.spans() {
            runs.withdraw(&(start..end), &mut ranges);
        }
        if ranges.is_empty() {
            return (runs.empty(), ranges);
        }
        let keep = retain(&ranges);
        if !keep.is_empty() {
            let mut changed = trames_shared::intervals::Ranges::default();
            for range in ranges.drain(..) {
                changed.insert(range.start, range.end);
            }
            for (base, at) in keep {
                runs.add(base, at);
                changed.remove(base, base + PAGE_SIZE);
            }
            ranges.extend(changed.spans().iter().map(|(&start, &end)| start..end));
        }
        let waiting = state.edit(|s| {
            let reader = s.readers.get_mut(&self.0.id).unwrap();
            reader.aliases = Some(runs.clone());
            if reader.parked && !s.writers.values().any(|b| reader.conflicts(b)) {
                reader.parked = false;
            }
            !s.writers.is_empty()
        });
        if waiting {
            self.0.layout.changed.notify_atomic();
        }
        (runs.empty(), ranges)
    }
}
impl Drop for Reader {
    fn drop(&mut self) {
        let (ready, owner) = self.layout.state.edit(|state| {
            let owner = state
                .readers
                .remove(&self.id)
                .expect("registered layout reader");
            (!state.writers.is_empty(), owner)
        });
        drop(owner);
        self.stop.unregister(self.id);
        if ready {
            self.layout.changed.notify_atomic();
        }
    }
}
impl LayoutWrite {
    pub fn layout(&self) -> &Arc<Layout> {
        &self.layout
    }
    pub fn readers(&self) -> Vec<MemoryReport> {
        self.layout.readers_in(&self.bytes)
    }
    pub fn ready(&self) -> bool {
        self.layout.state.inspect(|state| state.ready(&self.bytes))
    }
    pub fn try_enter(mut self) -> Result<LayoutExclusive, Self> {
        self.entered = self.layout.state.edit(|state| {
            if !state.ready(&self.bytes) {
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
                state.writers.remove(&self.id);
                // A parked mm cannot re-enter before reconciling the
                // actual file events. A subsequent writer must therefore
                // request quiescence afresh when it is the last one out.
                let readers = state.readers.clone();
                for (&id, reader) in &readers {
                    if reader.parked && !state.writers.values().any(|b| reader.conflicts(b)) {
                        state.readers.get_mut(&id).unwrap().parked = false;
                    }
                }
                if self.entered {
                    state.active = false;
                }
            },
            |state| {
                self.layout
                    .pending
                    .store(!state.writers.is_empty(), Ordering::Relaxed)
            },
        );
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
    fn positioned_readers_only_stop_for_intersections_and_retain_unmodified_leaves() {
        let mm = Memory::default();
        let other = Memory::default();
        let layout = Arc::new(Layout::default());
        let read = layout
            .try_read_page(mm.memory_report(), 0x10000, Some(0), false, Arc::default())
            .unwrap();
        let peer = layout
            .try_read_page(
                other.memory_report(),
                0x40000,
                Some(0),
                false,
                Arc::default(),
            )
            .unwrap();
        assert!(read.admit(0x11000, Some(PAGE_SIZE), false));
        assert!(read.admit(0x21000, Some(PAGE_SIZE), false));
        let write = layout.write_range(PAGE_SIZE..PAGE_SIZE * 2);
        assert_eq!(write.readers().len(), 1);
        assert!(read.pending() && !peer.pending());
        assert!(!peer.admit(0x41000, Some(PAGE_SIZE), false));
        assert!(peer.admit(0x42000, Some(PAGE_SIZE * 2), false));
        assert!(!write.ready());
        read.0.stop.pause(None);
        assert!(write.ready());
        let guard = write.try_enter().ok().unwrap();
        assert!(read
            .withdraw(&Default::default(), |_| Vec::new())
            .1
            .is_empty());
        drop(guard);
        assert!(!read.pending());
        let mut changed = trames_shared::intervals::Ranges::default();
        changed.insert(PAGE_SIZE + 7, PAGE_SIZE + 8);
        let (empty, mut revoked) = read.withdraw(&changed, |_| Vec::new());
        revoked.sort_by_key(|r| r.start);
        assert!(!empty);
        assert_eq!(revoked, [0x11000..0x12000, 0x21000..0x22000]);
        assert!(layout.write_range(PAGE_SIZE..PAGE_SIZE * 2).ready());
        assert_eq!(layout.write_range(0..1).readers().len(), 2);
        assert!(!read.forget(0x10000..0x11000, Some(0), true));
        let writer = layout.write_range(0..1);
        assert_eq!(writer.readers().len(), 2);
        assert!(read.published());
        assert_eq!(writer.readers().len(), 1);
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
