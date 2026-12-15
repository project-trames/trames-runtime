// SPDX-License-Identifier: GPL-3.0-or-later
//! One suspended signal or rseq operation per task. The executor serializes
//! first entry with exec/exit. A resumed operation may be withdrawn while
//! outside the gate, even by the memory provider itself.
use crate::sync::{Lock, ShortLocks};
use alloc::boxed::Box;
use core::sync::atomic::{AtomicU64, Ordering::Relaxed};

pub struct FrameSlot<P: ShortLocks, T> {
    // Odd while parked or claimed. All writes are under the gate, which
    // publishes the payload. Outside it the scheduler needs only a hint.
    generation: AtomicU64,
    entry: P::Gate<Option<Box<T>>>,
}
impl<P: ShortLocks, T> Default for FrameSlot<P, T> {
    fn default() -> Self {
        Self {
            generation: AtomicU64::new(0),
            entry: P::Gate::from(None),
        }
    }
}
impl<P: ShortLocks, T> FrameSlot<P, T> {
    pub fn pending(&self) -> bool {
        self.generation.load(Relaxed) & 1 != 0
    }
    /// The first synchronous attempt needs neither a gate nor a box.
    pub fn park(&self, entry: Box<T>) {
        let mut slot = self.entry.guard();
        let idle = self.generation.load(Relaxed);
        assert_eq!(idle & 1, 0, "one original signal boundary per task");
        *slot = Some(entry);
        self.generation.store(idle.wrapping_add(1), Relaxed);
    }
    /// The attempt returns (output, suspend again). Never run a user copy,
    /// release a subscription or destroy an owned frame under the gate.
    pub fn resume<R>(&self, attempt: impl FnOnce(&mut T) -> (R, bool)) -> Option<R> {
        let (mut entry, claimed) = {
            let mut slot = self.entry.guard();
            (slot.take()?, self.generation.load(Relaxed))
        };
        let (result, pending) = attempt(&mut entry);
        let mut slot = self.entry.guard();
        if self.generation.load(Relaxed) != claimed {
            // Discard won. A replacement may already be parked or claimed.
            return None;
        }
        if pending {
            *slot = Some(entry);
        } else {
            self.generation.store(claimed.wrapping_add(1), Relaxed);
        }
        Some(result)
    }
    pub fn discard(&self) {
        let retired = {
            let mut slot = self.entry.guard();
            let active = self.generation.load(Relaxed);
            if active & 1 == 0 {
                return;
            }
            self.generation.store(active.wrapping_add(1), Relaxed);
            slot.take()
        };
        drop(retired);
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use crate::sync::Hosted;
    use std::{sync::Barrier, thread};

    #[test]
    fn a_claimed_frame_can_be_cancelled_and_replaced_before_its_executor_returns() {
        let slot = FrameSlot::<Hosted, usize>::default();
        let rendezvous = Barrier::new(2);
        thread::scope(|threads| {
            threads.spawn(|| {
                for i in 0..1024 {
                    rendezvous.wait();
                    assert!(slot.pending());
                    assert!(slot.resume::<()>(|_| unreachable!()).is_none());
                    slot.discard();
                    assert!(!slot.pending());
                    slot.park(Box::new(i + 1));
                    rendezvous.wait();
                }
            });
            for i in 0..1024 {
                slot.park(Box::new(i));
                let stale = slot.resume(|entry| {
                    assert_eq!(*entry, i);
                    rendezvous.wait();
                    rendezvous.wait();
                    (*entry, i % 2 == 0)
                });
                assert_eq!(stale, None);
                assert!(slot.pending());
                assert_eq!(slot.resume(|entry| (*entry, false)), Some(i + 1));
                assert!(!slot.pending());
            }
        });
    }

    #[test]
    fn retirement_and_output_destruction_never_hold_the_frame_gate() {
        struct Check(alloc::sync::Weak<FrameSlot<Hosted, Check>>);
        impl Drop for Check {
            fn drop(&mut self) {
                assert!(self.0.upgrade().unwrap().entry.try_lock().is_ok());
            }
        }
        let slot = alloc::sync::Arc::new(FrameSlot::default());
        let check = || Check(alloc::sync::Arc::downgrade(&slot));
        slot.park(Box::new(check()));
        slot.discard();
        slot.park(Box::new(check()));
        slot.resume(|_| ((), false)).unwrap();
        slot.park(Box::new(check()));
        assert!(slot
            .resume(|_| {
                slot.discard();
                (check(), true)
            })
            .is_none());
    }
}
