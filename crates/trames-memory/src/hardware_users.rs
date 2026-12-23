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
// No execution or borrowed memory. The CPU may still resume the exact
// resident root. A writer takes this right away before dropping old PFNs.
const PARKED: u8 = 3;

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
        // Switching back after a different mm can leave PARKED here. We
        // hold the installer permit, so no withdrawal can race this store.
        // The cold path validated the new root before making it current.
        debug_assert!(matches!(slot.state.load(Acquire), IDLE | PARKED));
        slot.state.store(RUNNING, Release);
    }

    /// The worker has stopped all user access. A concurrent invalidator
    /// either cancels our parked right or hands us its acknowledgement.
    pub fn park(&self, cpu: usize) {
        match self.cpus[cpu]
            .state
            .compare_exchange(RUNNING, PARKED, Release, Acquire)
        {
            // The issuing CPU can already have left during its own edit.
            Ok(_) | Err(IDLE) => {}
            Err(LEAVING) => self.leave(cpu),
            Err(_) => unreachable!("already parked hardware user"),
        }
    }
    /// Only the owner of the same physical slot can attempt this. Check
    /// the retained binding and its generation before using any translation.
    /// A successful CAS orders us against every withdrawal of this slot:
    /// either it already cancelled PARKED, or it now sees a real user.
    pub fn resume(&self, cpu: usize) -> bool {
        self.cpus[cpu]
            .state
            .compare_exchange(PARKED, RUNNING, AcqRel, Acquire)
            .is_ok()
    }

    /// Only on the executing CPU, before parking. A withdrawn slot
    /// cannot use a dormant translation for a kernel access.
    pub fn current(&self, cpu: usize) -> bool {
        self.cpus[cpu].state.load(Acquire) == RUNNING
    }

    /// Check on return to userspace *after* publishing interruptibility.
    /// The matching request publishes LEAVING before checking that CPU's
    /// interruptibility. At least one side must observe the other.
    pub fn stale(&self, cpu: usize) -> bool {
        self.cpus[cpu].state.load(SeqCst) == LEAVING
    }

    /// Only an mm writer or a sole installer can rely on the negative result.
    pub fn any_except(&self, except: Option<usize>) -> bool {
        self.cpus.iter().enumerate().any(|(i, cpu)| {
            Some(i) != except && matches!(cpu.state.load(Acquire), RUNNING | LEAVING)
        })
    }

    // The writer gate excludes cold installation. PARKED -> IDLE races
    // only with this CPU's PARKED -> RUNNING. A negative result therefore
    // excludes later entry until the gate reopens. Never invalidate a live
    // CPU without letting the caller preserve pins or decline a COW split.
    fn cancel(slot: &Cpu<T>) -> bool {
        if slot.state.load(Acquire) == IDLE {
            return false;
        }
        matches!(
            slot.state.compare_exchange(PARKED, IDLE, AcqRel, Acquire),
            Err(RUNNING | LEAVING)
        )
    }
    pub fn revoke_parked(&self, except: Option<usize>) -> bool {
        let mut running = false;
        for (i, slot) in self.cpus.iter().enumerate() {
            if Some(i) != except {
                running |= Self::cancel(slot);
            }
        }
        running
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
            if !Self::cancel(cpu) {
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
                let prior = cpu.state.try_update(SeqCst, Acquire, |old| match old {
                    IDLE => None,
                    PARKED => Some(IDLE),
                    _ => Some(LEAVING),
                });
                if matches!(prior, Ok(RUNNING | LEAVING)) {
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
    fn dormant_registration_survives_turns_but_never_withdrawal() {
        let users = HardwareUsers::<(), 2>::default();
        users.enter(0);
        for _ in 0..512 {
            users.park(0);
            assert!(!users.current(0));
            assert!(!users.any_except(None));
            assert!(users.resume(0));
        }
        users.park(0);
        assert!(users.withdraw(Vec::new()).is_none());
        assert!(!users.resume(0));
        users.enter(0);
        users.enter(1);
        users.park(1);
        assert!(!users.revoke_parked(Some(0)));
        assert!(!users.resume(1));
        let wait = users.withdraw(Vec::new()).unwrap();
        assert!(!wait.ready());
        users.park(0);
        assert!(wait.ready());
        assert!(!users.resume(0));
    }

    #[test]
    fn switching_back_installs_over_a_dormant_slot_without_a_false_resume() {
        let a = HardwareUsers::<(), 1>::default();
        let b = HardwareUsers::<(), 1>::default();
        a.enter(0);
        a.park(0);
        b.enter(0);
        assert!(!a.current(0) && b.current(0));
        b.park(0);
        a.enter(0);
        assert!(a.current(0) && !b.current(0));
        assert!(b.withdraw(Vec::new()).is_none());
        let wait = a.withdraw(Vec::new()).unwrap();
        assert!(!wait.ready());
        a.park(0);
        assert!(wait.ready());
        assert!(!a.resume(0) && !b.resume(0));
    }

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
    fn parked_cpus_cannot_reenter_after_withdrawal_races() {
        let users = HardwareUsers::<Arc<u64>, 1>::default();
        let start = Barrier::new(2);
        let end = Barrier::new(2);
        let pin = Arc::new(42);
        thread::scope(|s| {
            s.spawn(|| {
                for round in 0..4096 {
                    users.enter(0);
                    if round % 2 == 1 {
                        users.park(0);
                    }
                    start.wait();
                    if round % 2 == 0 || users.resume(0) {
                        users.park(0);
                    }
                    end.wait();
                    start.wait();
                }
            });
            for _ in 0..4096 {
                start.wait();
                let wait = users.withdraw(alloc::vec![pin.clone()]);
                end.wait();
                assert!(wait.is_none_or(|wait| wait.ready()));
                assert!(!users.resume(0));
                assert_eq!(Arc::strong_count(&pin), 1);
                start.wait();
            }
        });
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
