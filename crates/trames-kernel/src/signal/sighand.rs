// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux sighand ownership. A table and its object lock are shared only by
//! CLONE_SIGHAND peers. Delivery and disposition changes use that same lock.
use super::{Action, ActionTable, Fault, Info, IoContext};
use crate::sync::Lock;
use alloc::sync::Arc;

pub struct Sighand<L>(Arc<L>);
impl<L: Lock<ActionTable>> Default for Sighand<L> {
    fn default() -> Self {
        Self(Arc::new(ActionTable::default().into()))
    }
}
impl<L: Lock<ActionTable>> Clone for Sighand<L> {
    /// Fork takes a private snapshot. Allocate after releasing the source.
    fn clone(&self) -> Self {
        let snapshot = *self.0.guard();
        Self(Arc::new(snapshot.into()))
    }
}
impl<L: Lock<ActionTable>> Sighand<L> {
    pub fn shared(&self) -> Self {
        Self(self.0.clone())
    }
    pub fn exec(&self) -> Self {
        let snapshot = *self.0.guard();
        Self(Arc::new(snapshot.exec().into()))
    }
    pub fn get(&self, signal: usize) -> Action {
        self.0.guard().get(signal)
    }
    pub fn set(&self, signal: usize, action: Action) {
        self.0.guard().set(signal, action);
    }
    pub fn set_handler(&self, signal: usize, handler: u64) {
        self.0.guard().set_handler(signal, handler);
    }
    pub fn masks(&self) -> (u64, u64) {
        self.0.guard().masks()
    }
    /// The callback runs under sighand and may claim or modify pending
    /// records. Queue wakes, user copies and scheduling must follow unlock.
    pub fn with_action<R>(&self, sig: u32, body: impl FnOnce(Action) -> R) -> R {
        let table = self.0.guard();
        body(table.get(sig as usize))
    }
    pub fn exchange(
        &self,
        signal: usize,
        new: Option<Action>,
        changed: impl FnOnce(Action),
    ) -> Action {
        self.0.guard().exchange(signal, new, changed)
    }
    pub fn claim<T>(&self, signal: u32, take: impl FnOnce() -> Option<T>) -> Option<(Action, T)> {
        self.0.guard().claim(signal, take)
    }
    pub fn accept_handler(&self, signal: u32, action: Action) {
        if action.resets() {
            self.0.guard().accept(signal, action);
        }
    }
    /// Replace only coalesced ordinary payloads. The caller publishes the
    /// wake after releasing sighand and only for an accepted fault.
    #[must_use]
    pub fn fault_quiet<A: trames_execution::GuestAbi>(
        &self,
        fault: Fault,
        mask: u64,
        replace: impl FnOnce(Info),
    ) -> bool {
        if !(1..32).contains(&fault.signal) {
            return false;
        }
        self.with_action(fault.signal, |action| {
            let Some(info) = fault.precise::<A>(action, mask) else {
                return false;
            };
            replace(info);
            true
        })
    }
    /// A failed frame forces SIGSEGV. Serialize the mask change with the
    /// task context, then release that lock before enqueueing under sighand.
    pub fn force_frame_quiet(
        &self,
        signal: Option<u32>,
        fault: Fault,
        context: &impl Lock<IoContext>,
        current: impl FnOnce() -> u64,
        publish: impl FnOnce(u64),
        enqueue: impl FnOnce(Info),
    ) {
        debug_assert_eq!(fault.signal, 11);
        let mut table = self.0.guard();
        {
            let mut context = context.guard();
            if let Some(mask) = table.force_frame(signal, current()) {
                context.mask = mask;
                publish(mask);
            }
        }
        enqueue(Info {
            code: fault.code,
            fault: Some(fault.address),
            ..Default::default()
        });
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use crate::signal::{Mailbox, PendingQueue};
    use core::sync::atomic::{AtomicU64, Ordering::Relaxed};
    use std::{
        sync::{Barrier, Mutex},
        thread,
    };

    type Table = Sighand<Mutex<ActionTable>>;
    type Queue = Mailbox<(), Mutex<PendingQueue<()>>>;
    #[test]
    fn competing_handler_claims_consume_one_reset_and_one_record() {
        let actions = Table::default();
        let queue = Queue::default();
        let once = Action {
            handler: 0x1234,
            flags: 0x8000_0000,
            ..Action::default()
        };
        actions.set(34, once);
        let fork = actions.clone();
        for _ in 0..2 {
            queue.push_quiet(34, Info::default(), |_| None).unwrap();
        }
        let start = Barrier::new(4);
        let winners = AtomicU64::new(0);
        thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    let peer = actions.shared();
                    start.wait();
                    if let Some((action, _)) = peer.claim(34, || queue.take(34)) {
                        assert_eq!(action, once);
                        winners.fetch_add(1, Relaxed);
                    }
                });
            }
        });
        assert_eq!(winners.load(Relaxed), 1);
        assert_eq!(actions.get(34).handler, 0);
        assert_eq!(fork.get(34), once);
        assert!(queue.take(34).is_some());
        assert!(queue.take(34).is_none());
        actions.set_handler(34, 0x5000);
        actions.accept_handler(34, once);
        assert_eq!(actions.get(34).handler, 0x5000);
    }
    #[test]
    fn failed_frame_releases_context_before_queueing_but_keeps_sighand() {
        let actions = Table::default();
        let context = Mutex::new(IoContext {
            mask: 0x404,
            ..Default::default()
        });
        let mask = AtomicU64::new(0x404);
        actions.set_handler(11, 1);
        let fault = Fault {
            signal: 11,
            code: 2,
            address: 0x2345,
        };
        actions.force_frame_quiet(
            Some(10),
            fault,
            &context,
            || mask.load(Relaxed),
            |m| mask.store(m, Relaxed),
            |info| {
                assert_eq!(context.try_lock().unwrap().mask, 4);
                assert_eq!(mask.load(Relaxed), 4);
                assert!(actions.0.try_lock().is_err());
                assert_eq!((info.code, info.fault), (2, Some(0x2345)));
            },
        );
        assert_eq!(actions.get(11).handler, 0);
    }
}
