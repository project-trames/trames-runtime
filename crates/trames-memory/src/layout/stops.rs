// SPDX-License-Identifier: GPL-3.0-or-later
//! One stop subscription per mm, including for aliases first touched after
//! subscription. Only writers of a conflicting range enqueue a reader.
use super::*;
use alloc::sync::Weak;

#[derive(Default)]
pub(crate) struct Stops {
    requested: Catalog<Index<Arc<Request>>>,
    active: AtomicBool,
    ready: Arc<Readiness>,
}

// Neither a cancelled writer nor a pending notice keeps the inode alive.
// The identity of the request distinguishes a late prune from a new writer.
struct Request {
    layout: Weak<Layout>,
}

impl Stops {
    pub(super) fn request(&self, layout: &Arc<Layout>, id: u64) {
        let request = Arc::new(Request {
            layout: Arc::downgrade(layout),
        });
        self.requested.edit_and_publish(
            |entries| entries.insert(id, request.clone()),
            |_| self.active.store(true, Ordering::Relaxed),
        );
        self.ready.notify_atomic();
    }
    pub(super) fn unregister(&self, id: u64) {
        self.remove(id, None);
    }
    fn remove(&self, id: u64, expected: Option<&Arc<Request>>) {
        if !self.active.load(Ordering::Relaxed) {
            return;
        }
        self.requested.edit_and_publish(
            |entries| {
                if expected
                    .is_none_or(|old| entries.get(&id).is_some_and(|new| Arc::ptr_eq(old, new)))
                {
                    entries.remove(&id);
                }
            },
            |entries| self.active.store(!entries.is_empty(), Ordering::Relaxed),
        );
    }

    // The layout lock and the mm stop index are never nested. A scan of
    // delivered requests never visits a mapping of an unrelated object.
    fn visit(&self, mut check: impl FnMut(&Arc<Layout>, u64) -> bool, first: bool) -> bool {
        if !self.active.load(Ordering::Relaxed) {
            return false;
        }
        let entries = self.requested.inspect(Clone::clone);
        let mut any = false;
        for (&id, request) in &entries {
            if request
                .layout
                .upgrade()
                .is_some_and(|layout| check(&layout, id))
            {
                if first {
                    return true;
                }
                any = true;
            } else {
                self.remove(id, Some(request));
            }
        }
        any
    }
    pub(crate) fn pending(&self) -> bool {
        self.visit(|layout, id| layout.reader_pending(id), true)
    }
    pub(crate) fn subscribe(&self, signal: &Arc<IoSignal>) -> IoSubscription {
        let subscription = self.ready.subscribe(signal);
        if self.pending() {
            signal.notify();
        }
        subscription
    }
    pub(crate) fn pause(&self, mut waits: Option<&mut Vec<Arc<Layout>>>) {
        self.visit(
            |layout, id| {
                if !layout.pause_reader(id) {
                    return false;
                }
                if let Some(waits) = waits.as_deref_mut() {
                    waits.push(layout.clone());
                }
                true
            },
            false,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Memory;
    use trames_shared::IoWake;

    struct Wake;
    impl IoWake for Wake {
        fn wake_io(&self, _: &Arc<IoSignal>) {}
    }
    fn registration(
        layout: &Arc<Layout>,
        stops: &Arc<Stops>,
        owner: &MemoryReport,
        at: u64,
    ) -> LayoutRead {
        layout
            .try_read_page(owner.clone(), 0x10000, Some(at), false, stops.clone())
            .unwrap()
    }

    #[test]
    fn subscription_precedes_first_fault_and_checks_only_conflicting_files() {
        let mm = Memory::default();
        let owner = mm.memory_report();
        let stops = Arc::<Stops>::default();
        let target: Arc<dyn IoWake> = Arc::new(Wake);
        let signal = IoSignal::new(1, Arc::downgrade(&target));
        let _subscription = stops.subscribe(&signal);
        let other = Arc::new(Layout::default());
        let unrelated = other.write();
        let files: Vec<_> = (0..1024)
            .map(|_| {
                let layout = Arc::new(Layout::default());
                let read = registration(&layout, &stops, &owner, 0);
                (layout, read)
            })
            .collect();
        let outside = files[8].0.write_range(PAGE_SIZE..PAGE_SIZE * 2);
        assert!(unrelated.ready() && outside.ready());
        assert!(!signal.ready() && !stops.pending());
        let inside = files[700].0.write_range(1..2);
        assert!(signal.ready() && stops.pending());
        assert_eq!(stops.requested.inspect(Index::len), 1);
        let mut waits = Vec::new();
        stops.pause(Some(&mut waits));
        assert_eq!(waits.len(), 1);
        assert_eq!(waits[0].identity(), files[700].0.identity());
        let guard = inside.try_enter().ok().unwrap();
        assert!(stops.pending());
        drop(guard);
        assert!(!stops.pending());
        assert_eq!(stops.requested.inspect(Index::len), 0);
    }

    #[test]
    fn a_late_prune_cannot_forget_a_new_request_or_release_a_reused_registration() {
        let mm = Memory::default();
        let stops = Arc::<Stops>::default();
        let owner = mm.memory_report();
        let layout = Arc::new(Layout::default());
        let first = registration(&layout, &stops, &owner, 0);
        let writer = layout.write();
        let id = first.0.id;
        let stale = stops.requested.inspect(|set| set[&id].clone());
        drop(writer);
        let next = layout.write();
        stops.remove(id, Some(&stale));
        assert!(stops.pending());
        assert!(!next.ready());
        drop(first);
        assert!(next.ready());
        assert!(!stops.pending());
        let child = layout
            .try_read_page(owner, 0x20000, Some(0), true, stops.clone())
            .unwrap();
        assert!(stops.pending());
        assert!(next.ready());
        drop(next);
        assert!(!stops.pending());
        let final_write = layout.write();
        assert!(!final_write.ready());
        drop(child);
        assert!(final_write.ready());
    }

    #[test]
    fn removal_of_the_last_conflicting_alias_does_not_park_the_surviving_range() {
        let mm = Memory::default();
        let stops = Arc::<Stops>::default();
        let layout = Arc::new(Layout::default());
        let read = registration(&layout, &stops, &mm.memory_report(), 0);
        assert!(read.admit(0x11000, Some(PAGE_SIZE), false));
        let writer = layout.write_range(0..1);
        stops.pause(None);
        let guard = writer.try_enter().ok().unwrap();
        assert!(!read.forget(0x10000..0x11000, Some(0), false));
        assert!(!stops.pending());
        let second = layout.write_range(PAGE_SIZE..PAGE_SIZE + 1);
        drop(guard);
        assert!(!second.ready());
        assert!(stops.pending());
        stops.pause(None);
        assert!(second.ready());
        drop(second);
        assert!(!stops.pending());
    }
}
