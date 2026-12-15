// SPDX-License-Identifier: GPL-3.0-or-later
//! One thread or process signal queue and its published readiness. Producers
//! can update several queues quietly under a disposition transaction, then
//! advance the generation and notify after releasing all object locks.
use super::{Delivery, Info, PendingQueue};
use crate::sync::Lock;
use core::{
    marker::PhantomData,
    sync::atomic::{AtomicU64, Ordering::Relaxed},
};

/// The object lock protects payloads and sender lifetimes. It need not be a
/// spinlock: queue insertion can allocate and retain a PID reference.
pub struct Mailbox<S, L> {
    pending: L,
    bits: AtomicU64,
    epoch: AtomicU64,
    sender: PhantomData<S>,
}
impl<S, L: Lock<PendingQueue<S>>> Default for Mailbox<S, L> {
    fn default() -> Self {
        Self {
            pending: PendingQueue::default().into(),
            bits: AtomicU64::new(0),
            epoch: AtomicU64::new(0),
            sender: PhantomData,
        }
    }
}
impl<S, L: Lock<PendingQueue<S>>> Mailbox<S, L> {
    pub fn bits(&self) -> u64 {
        self.bits.load(Relaxed)
    }
    pub fn epoch(&self) -> u64 {
        self.epoch.load(Relaxed)
    }
    pub fn changed(&self) {
        self.epoch.fetch_add(1, Relaxed);
    }
    /// A hint only. A concurrent reader can win the claim. Never access a
    /// payload or infer a sender's lifetime from the relaxed bitmap.
    pub fn next(&self, mask: u64) -> Option<u32> {
        super::pending::select(self.bits() & mask)
    }
    pub fn peek(&self, sig: u32) -> Option<Info> {
        self.pending.guard().peek(sig)
    }
    pub fn first_fault(&self) -> Option<u32> {
        self.pending.guard().first_fault()
    }

    /// Unblocking must observe prior enqueues, or the producer must see
    /// the new mask before selecting a wake target. Acquire in thread then
    /// process order, resolving a lazy process queue before either lock.
    pub fn publish_mask<'a>(&self, process: impl FnOnce() -> &'a Self, slot: &AtomicU64, mask: u64)
    where
        Self: 'a,
    {
        if slot.load(Relaxed) & !mask == 0 {
            slot.store(mask, Relaxed);
            return;
        }
        let shared = process();
        let _private = self.pending.guard();
        let _process = shared.pending.guard();
        slot.store(mask, Relaxed);
    }
    fn update<R>(&self, f: impl FnOnce(&mut PendingQueue<S>) -> R) -> R {
        let mut queue = self.pending.guard();
        let before = queue.bits();
        let result = f(&mut queue);
        if queue.bits() != before {
            self.bits.store(queue.bits(), Relaxed);
        }
        result
    }
    pub fn push_quiet(
        &self,
        sig: u32,
        info: Info,
        retain: impl FnOnce(u32) -> Option<S>,
    ) -> Result<bool, u32> {
        self.update(|q| q.push_with(sig, info, retain))
    }
    pub fn timer_quiet(
        &self,
        sig: u32,
        info: Info,
        retain: impl FnOnce(u32) -> Option<S>,
    ) -> (i32, bool) {
        self.update(|q| q.timer(sig, info, retain))
    }
    pub fn replace_fault_quiet(&self, sig: u32, info: Info) {
        self.update(|q| q.replace_fault(sig, info));
    }
    pub fn resume_observed_quiet(&self, sig: u32, info: Delivery<S>) {
        self.update(|q| q.resume_observed(sig, info));
    }
    pub fn restore_quiet(&self, sig: u32, info: Delivery<S>) {
        self.update(|q| q.restore(sig, info));
    }
    fn claim<R>(&self, claim: impl FnOnce(&mut PendingQueue<S>) -> Option<R>) -> Option<R> {
        let record = self.update(claim)?;
        self.changed();
        Some(record)
    }
    pub fn take(&self, sig: u32) -> Option<Delivery<S>> {
        self.claim(|q| q.remove(&sig))
    }
    pub fn take_for_trace(&self, sig: u32) -> Option<Delivery<S>> {
        self.claim(|q| q.remove_for_trace(sig))
    }
    pub fn dequeue(&self, mask: u64) -> Option<(u32, Delivery<S>)> {
        if self.bits() & mask == 0 {
            return None;
        }
        self.claim(|q| q.dequeue(mask))
    }
    pub fn discard(&self, sig: u32) {
        let removed = self.update(|q| q.detach(sig));
        if removed.is_some() {
            self.changed();
        }
    }
    pub fn clear(&self) {
        // Release retained senders and free the old queues after unlocking.
        let old = self.update(core::mem::take);
        if !old.is_empty() {
            self.changed();
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use alloc::{sync::Arc, sync::Weak};
    use std::{sync::Barrier, sync::Mutex, thread};
    type Queue = Mailbox<(), Mutex<PendingQueue<()>>>;
    #[test]
    fn candidates_use_published_bits_but_only_one_reader_claims_each_record() {
        let queue = Queue::default();
        for sig in 1..=64 {
            assert_eq!(queue.push_quiet(sig, Info::default(), |_| None), Ok(true));
        }
        {
            let guard = queue.pending.lock().unwrap();
            let mut mask = 0xadef7913u64;
            for _ in 0..65536 {
                mask = mask.wrapping_mul(6364136223846793005).wrapping_add(1);
                assert_eq!(queue.next(mask), guard.next(mask));
            }
        }
        let hits = AtomicU64::new(0);
        let start = Barrier::new(4);
        thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    start.wait();
                    while let Some(sig) = queue.next(u64::MAX) {
                        if queue.take(sig).is_some() {
                            let bit = 1u64 << (sig - 1);
                            assert_eq!(hits.fetch_or(bit, Relaxed) & bit, 0);
                        }
                    }
                });
            }
        });
        assert_eq!(hits.load(Relaxed), u64::MAX);
        assert_eq!((queue.bits(), queue.epoch()), (0, 64));
    }
    #[test]
    fn unblocking_observes_the_enqueue_or_the_sender_observes_unblocking() {
        let private = Queue::default();
        let process = Queue::default();
        let mask = AtomicU64::new(0);
        let phase = Barrier::new(2);
        let sender_saw_unblocked = core::sync::atomic::AtomicBool::new(false);
        let queue = |i: usize| if i & 1 == 0 { &private } else { &process };
        let bit = 1 << 9;
        thread::scope(|scope| {
            scope.spawn(|| {
                for i in 0..4096 {
                    phase.wait();
                    assert_eq!(queue(i).push_quiet(10, Info::default(), |_| None), Ok(true));
                    sender_saw_unblocked.store(mask.load(Relaxed) & bit == 0, Relaxed);
                    phase.wait();
                }
            });
            for i in 0..4096 {
                private.publish_mask(|| panic!("blocking needs no process queue"), &mask, bit);
                phase.wait();
                private.publish_mask(|| &process, &mask, 0);
                let seen = queue(i).next(bit);
                phase.wait();
                assert!(seen == Some(10) || sender_saw_unblocked.load(Relaxed));
                assert!(queue(i).take(10).is_some());
            }
        });
    }
    #[test]
    fn sender_lifetimes_end_after_unlock_on_discard_and_clear() {
        type Retained = Mailbox<Sender, Mutex<PendingQueue<Sender>>>;
        struct Sender(Weak<Retained>);
        impl Drop for Sender {
            fn drop(&mut self) {
                let q = self.0.upgrade().unwrap();
                assert!(q.pending.try_lock().is_ok());
            }
        }
        let queue = Arc::new(Retained::default());
        for sig in [10, 34, 34] {
            queue
                .push_quiet(
                    sig,
                    Info {
                        sender: 4,
                        ..Default::default()
                    },
                    |_| Some(Sender(Arc::downgrade(&queue))),
                )
                .unwrap();
        }
        queue.discard(34);
        queue.discard(34);
        queue.clear();
        queue.clear();
        assert_eq!((queue.epoch(), queue.bits()), (2, 0));
    }
}
