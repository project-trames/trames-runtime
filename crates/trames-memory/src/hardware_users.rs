// SPDX-License-Identifier: GPL-3.0-or-later
//! Hardware execution with a fixed set of physical CPU slots. The mm's
//! mapping gate serializes installations and withdrawal, not user execution.
//! A stopped CPU must invalidate its resident root before using it again.
//! TlbDomain handles the different case of dynamically registered host CPUs.
use crate::PageWait;
use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::sync::atomic::{
    AtomicU8,
    Ordering::{AcqRel, Acquire, Release, SeqCst},
};
use trames_shared::state::Slot;

const IDLE: u8 = 0;
const RUNNING: u8 = 1;
const LEAVING: u8 = 2;

/// The original operation may be cancelled. Each old user independently
/// retains the affected storage until it has relinquished access.
struct Withdrawal<T> {
    pins: Vec<T>,
    wait: Arc<PageWait>,
}

impl<T> Drop for Withdrawal<T> {
    fn drop(&mut self) {
        self.pins.clear();
        self.wait.finish();
    }
}

// Allocate before taking a slot. Detach the entire list at once. Independent
// modifications can overlap and need not await later generations.
struct Link<T> {
    withdrawal: Arc<Withdrawal<T>>,
    next: Option<Box<Self>>,
}

struct Cpu<T> {
    state: AtomicU8,
    pending: Slot<Option<Box<Link<T>>>>,
}

/// N is the hardware topology, not a limit on tasks, mappings or requests.
/// A single CPU owns admission and retirement of its slot. Its next admission
/// cannot race its own retirement. Writers hold the mm gate through request.
pub struct HardwareUsers<T, const N: usize> {
    cpus: [Cpu<T>; N],
}

impl<T, const N: usize> Default for HardwareUsers<T, N> {
    fn default() -> Self {
        Self {
            cpus: core::array::from_fn(|_| Cpu {
                state: AtomicU8::new(IDLE),
                pending: Slot::default(),
            }),
        }
    }
}

impl<T, const N: usize> HardwareUsers<T, N> {
    /// Publish after validating root and generation, before releasing the
    /// installation reader. A later writer cannot overlook this CPU.
    pub fn enter(&self, cpu: usize) {
        let slot = &self.cpus[cpu];
        debug_assert_eq!(slot.state.load(Acquire), IDLE);
        slot.state.store(RUNNING, Release);
    }

    /// Check on return to userspace *after* publishing interruptibility.
    /// The matching request publishes LEAVING before checking that CPU's
    /// interruptibility. At least one side must observe the other.
    pub fn stale(&self, cpu: usize) -> bool {
        self.cpus[cpu].state.load(SeqCst) == LEAVING
    }

    /// Only an mm writer or a sole installer can rely on the negative result.
    pub fn any_except(&self, except: Option<usize>) -> bool {
        self.cpus
            .iter()
            .enumerate()
            .any(|(i, cpu)| Some(i) != except && cpu.state.load(Acquire) != IDLE)
    }

    /// No future user access by this CPU is permitted until revalidation.
    /// If racing a request, either the writer observes IDLE under the slot or
    /// we take its link. No lock spans notification or destruction of a pin.
    pub fn leave(&self, cpu: usize) {
        let cpu = &self.cpus[cpu];
        let old = cpu.state.swap(IDLE, AcqRel);
        debug_assert_ne!(old, IDLE);
        if old == LEAVING {
            let mut pending = cpu.pending.take();
            while let Some(mut link) = pending {
                pending = link.next.take();
            }
        }
    }

    /// Descriptors and the mandatory reentry barrier have been published.
    /// No new admissions until return. Registration covers even a previous
    /// withdrawal that has already asked a CPU to leave this root.
    pub fn withdraw(&self, pins: Vec<T>) -> Option<Arc<PageWait>> {
        let mut batch = None;
        let mut storage = Some(pins);
        for cpu in &self.cpus {
            if cpu.state.load(Acquire) == IDLE {
                continue;
            }
            let mut link = Some(Box::new(Link {
                withdrawal: batch
                    .get_or_insert_with(|| {
                        Arc::new(Withdrawal {
                            pins: storage.take().unwrap(),
                            wait: Arc::default(),
                        })
                    })
                    .clone(),
                next: None,
            }));
            cpu.pending.with(|pending| {
                // Never resurrect an already departed CPU. A concurrent exit
                // that sees LEAVING will take the list after this scope.
                if cpu
                    .state
                    .try_update(SeqCst, Acquire, |old| (old != IDLE).then_some(LEAVING))
                    .is_ok()
                {
                    let mut entry = link.take().unwrap();
                    entry.next = pending.take();
                    *pending = Some(entry);
                }
            });
        }
        let batch = batch?;
        let wait = batch.wait.clone();
        drop(batch);
        (!wait.ready()).then_some(wait)
    }

    /// Under the same writer, a second change may find an already-cleared
    /// PTE. It must not report success while a previous translation is usable.
    /// Each withdrawal links the new batch at the head of *every* old CPU,
    /// including ones already leaving. All remaining heads therefore refer
    /// to the same latest barrier. New users never extend that barrier.
    pub fn pending(&self) -> Option<Arc<PageWait>> {
        self.cpus.iter().find_map(|cpu| {
            if cpu.state.load(Acquire) != LEAVING {
                return None;
            }
            cpu.pending
                .with(|links| links.as_ref().map(|head| head.withdrawal.wait.clone()))
        })
    }

    /// Invoke only after releasing the mm writer and all short locks.
    pub fn notify(&self, mut kick: impl FnMut(usize)) {
        for i in 0..N {
            if self.stale(i) {
                kick(i);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::Barrier, thread};

    #[test]
    fn old_users_own_pins_and_slot_reuse_does_not_extend_a_previous_wait() {
        let users = HardwareUsers::<Arc<u64>, 131>::default();
        let page = Arc::new(45);
        assert!(users.withdraw(alloc::vec![page.clone()]).is_none());
        users.enter(64);
        users.enter(130);
        let first = users.withdraw(alloc::vec![page.clone()]).unwrap();
        let mut targets = Vec::new();
        users.notify(|i| targets.push(i));
        assert_eq!(targets, [64, 130]);
        assert!(users.any_except(Some(64)));
        assert!(users.stale(130));
        users.leave(64);
        users.enter(64);
        assert!(!users.stale(64) && !first.ready());
        let second = users.withdraw(alloc::vec![page.clone()]).unwrap();
        users.leave(130);
        assert!(first.ready() && !second.ready());
        assert_eq!(Arc::strong_count(&page), 2);
        assert!(!users.any_except(Some(64)));
        users.leave(64);
        assert!(second.ready());
        assert_eq!(Arc::strong_count(&page), 1);
    }

    #[test]
    fn a_second_edit_of_a_cleared_pte_observes_the_last_barrier_without_new_kicks() {
        let users = HardwareUsers::<u64, 3>::default();
        users.enter(0);
        let first = users.withdraw(alloc::vec![12]).unwrap();
        users.enter(1);
        assert!(Arc::ptr_eq(&first, &users.pending().unwrap()));
        let second = users.withdraw(alloc::vec![34]).unwrap();
        users.enter(2);
        let joined = users.pending().unwrap();
        assert!(Arc::ptr_eq(&second, &joined));
        assert!(!users.stale(2));
        users.leave(0);
        assert!(first.ready() && !joined.ready());
        assert!(Arc::ptr_eq(&joined, &users.pending().unwrap()));
        users.leave(1);
        assert!(joined.ready() && users.pending().is_none());
        users.leave(2);
    }

    #[test]
    fn cancelled_waiters_cannot_free_data_and_deep_retirement_is_iterative() {
        let users = HardwareUsers::<Arc<u64>, 1>::default();
        users.enter(0);
        let pin = Arc::new(42);
        for _ in 0..4096 {
            drop(users.withdraw(alloc::vec![pin.clone()]).unwrap());
        }
        assert_eq!(Arc::strong_count(&pin), 4097);
        users.leave(0);
        assert_eq!(Arc::strong_count(&pin), 1);
        assert!(!users.any_except(None));
    }

    #[test]
    fn retirement_racing_last_user_never_loses_acknowledgement() {
        let users = HardwareUsers::<Arc<u64>, 2>::default();
        let start = Barrier::new(2);
        let done = Barrier::new(2);
        let pin = Arc::new(42);
        thread::scope(|s| {
            s.spawn(|| {
                for _ in 0..4096 {
                    users.enter(1);
                    start.wait();
                    users.leave(1);
                    done.wait();
                    start.wait();
                }
            });
            for _ in 0..4096 {
                start.wait();
                let wait = users.withdraw(alloc::vec![pin.clone()]);
                done.wait();
                assert!(wait.is_none_or(|wait| wait.ready()));
                assert_eq!(Arc::strong_count(&pin), 1);
                start.wait();
            }
        });
    }
}
