// SPDX-License-Identifier: GPL-3.0-or-later
//! An exit is routed to its original group. Watch membership changes on
//! birth/reap. Callbacks only enqueue that watch, never look up a group.
use alloc::sync::{Arc, Weak};
use trames_kernel::task_control::Group;
use trames_shared::prelude::*;
use trames_shared::{
    collections::CatalogMap,
    queue::{Prepared, Registration, Requests},
    state::{Catalog, Slot},
    IoSignal, IoSubscription, IoWake, Readiness,
};

#[derive(Default)]
pub(crate) struct ExitGroups {
    watches: Catalog<CatalogMap<usize, Arc<Watch>>>,
    pending: Requests<Watch>,
    ready: Arc<Readiness>,
}
struct Watch {
    group: Weak<Group>,
    signal: Arc<IoSignal>,
    subscription: trames_shared::Published<IoSubscription>,
    groups: Weak<ExitGroups>,
    this: Weak<Self>,
    pending: Slot<Option<Registration<Self>>>,
}
impl IoWake for Watch {
    fn wake_io(&self, _: &Arc<IoSignal>) {
        if let (Some(groups), Some(watch)) = (self.groups.upgrade(), self.this.upgrade()) {
            groups.request(&watch);
        }
    }
}
impl IoWake for ExitGroups {
    fn wake_io(&self, _: &Arc<IoSignal>) {
        self.ready.notify_atomic();
    }
}
impl ExitGroups {
    fn request(&self, watch: &Arc<Watch>) {
        let mut prepared = Prepared::new(watch);
        // Directory snapshots are never held across a callback. Take only
        // watch -> FIFO. A consumer detaches first, then resets the watch.
        if watch.pending.with(|pending| {
            if pending.is_some() || !watch.signal.ready() {
                return false;
            }
            *pending = self.pending.submit_if(&mut prepared, || true);
            true
        }) {
            self.notify();
        }
    }
    pub fn watch(self: &Arc<Self>, group: &Arc<Group>) {
        let key = Arc::as_ptr(group).addr();
        if self.watches.inspect(|all| all.contains_key(&key)) {
            return;
        }
        let watch = Arc::new_cyclic(|this: &Weak<Watch>| {
            let signal = IoSignal::new(0, this.clone());
            Watch {
                group: Arc::downgrade(group),
                signal,
                subscription: Default::default(),
                groups: Arc::downgrade(self),
                this: this.clone(),
                pending: Slot::default(),
            }
        });
        let installed = self.watches.edit(|all| {
            if all.contains_key(&key) {
                return false;
            }
            all.insert(key, watch.clone());
            true
        });
        // Subscribe only the winning watch. Group::subscribe_exit checks
        // terminal state after subscribing, including a kill during insertion.
        if installed {
            assert!(watch
                .subscription
                .set(group.subscribe_exit(&watch.signal))
                .is_ok());
        }
    }
    pub fn subscribe(&self, signal: &Arc<IoSignal>) -> IoSubscription {
        let subscription = self.ready.subscribe(signal);
        // Only executor replacement replays already-terminal original groups.
        self.watches.with_snapshot(|all| {
            for watch in all.values() {
                if watch
                    .group
                    .upgrade()
                    .is_some_and(|g| g.termination().is_some())
                {
                    watch.signal.reset();
                    watch.signal.notify();
                }
            }
        });
        if !self.pending.is_empty() {
            self.notify();
        }
        subscription
    }
    pub fn take(&self) -> Vec<Arc<Group>> {
        let mut result = Vec::new();
        for watch in self.pending.drain() {
            drop(watch.pending.with(|pending| {
                watch.signal.reset();
                pending.take()
            }));
            let key = watch.group.as_ptr().addr();
            if !self
                .watches
                .inspect(|all| all.get(&key).is_some_and(|item| Arc::ptr_eq(item, &watch)))
            {
                continue;
            }
            if let Some(group) = watch.group.upgrade() {
                result.push(group);
            } else {
                self.remove(key, Some(&watch));
            }
        }
        result
    }
    pub fn notify(&self) {
        self.ready.notify_atomic();
    }
    fn remove(&self, key: usize, expected: Option<&Arc<Watch>>) {
        let retired = self.watches.edit(|all| {
            if expected
                .is_some_and(|watch| !all.get(&key).is_some_and(|item| Arc::ptr_eq(item, watch)))
            {
                return None;
            }
            all.remove(&key)
        });
        drop(retired);
    }
    pub fn retire(&self, group: &Arc<Group>) {
        self.remove(Arc::as_ptr(group).addr(), None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn retirement_uses_original_watch_across_replacement_and_terminal_replay() {
        let exits = Arc::new(ExitGroups::default());
        let groups: Vec<_> = (0..64).map(|_| Arc::new(Group::default())).collect();
        for group in &groups {
            exits.watch(group);
        }
        let stale = exits
            .watches
            .inspect(|all| all[&Arc::as_ptr(&groups[2]).addr()].clone());
        groups[2].request_exit(9);
        exits.retire(&groups[2]);
        exits.watch(&groups[2]);
        stale.signal.reset();
        stale.signal.notify();
        groups[42].request_exit(17);
        let selected = exits.take();
        assert_eq!(selected.len(), 2);
        for id in [2, 42] {
            assert!(selected.iter().any(|g| Arc::ptr_eq(g, &groups[id])));
        }
        assert!(exits.take().is_empty());
        exits.retire(&groups[42]);
        // The subscribing executor may change while a terminal is waiting.
        struct Target;
        impl IoWake for Target {
            fn wake_io(&self, _: &Arc<IoSignal>) {}
        }
        let target: Arc<dyn IoWake> = Arc::new(Target);
        let reader = IoSignal::new(0, Arc::downgrade(&target));
        let _guard = exits.subscribe(&reader);
        assert!(reader.ready());
        let replay = exits.take();
        assert_eq!(replay.len(), 1);
        assert!(Arc::ptr_eq(&replay[0], &groups[2]));
    }
}
