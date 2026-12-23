// SPDX-License-Identifier: GPL-3.0-or-later
//! Hosted blocking adapter. Registration, interrupt selection and completion
//! belong to the same no_std walker registry used by the kernel.
use alloc::sync::Arc;
use parking_lot::{Condvar, Mutex, RwLock};
use trames_execution::memory::changes::MappingChanges;
use trames_execution::memory::tlb::{Pending, Registration, Registry, TlbInterrupt};
use trames_shared::collections::HashMap;

/// Only installed Hosted translations need a marker after the exact edit
/// journal expires. Both table formats interleave block keys by low bits.
/// Never allocate entries for holes or hold two shards together.
pub fn visit_table_edits<S, C, const N: usize>(
    shards: &[Mutex<S>; N],
    block: u64,
    ranges: &[core::ops::Range<u64>],
    chunks: fn(&mut S) -> &mut HashMap<u64, C>,
    mut visit: impl FnMut(&mut C),
) {
    debug_assert!(N.is_power_of_two());
    let changes = MappingChanges::new(Some(ranges));
    if let Some(keys) = changes.direct_blocks(block, N) {
        for key in keys {
            if let Some(chunk) = chunks(&mut shards[key as usize & (N - 1)].lock()).get_mut(&key) {
                visit(chunk);
            }
        }
        return;
    }
    for shard in shards {
        for (&key, chunk) in chunks(&mut shard.lock()) {
            if changes.intersects(key * block, block) {
                visit(chunk);
            }
        }
    }
}

struct Inner<I> {
    walkers: RwLock<Registry<I>>,
    wait: Mutex<()>,
    changed: Condvar,
}
impl<I> Inner<I> {
    fn notify(&self) {
        let _wait = self.wait.lock();
        self.changed.notify_all();
    }
}

pub struct TlbDomain<I>(Arc<Inner<I>>);
impl<I> Default for TlbDomain<I> {
    fn default() -> Self {
        Self(Arc::new(Inner {
            walkers: RwLock::default(),
            wait: Mutex::new(()),
            changed: Condvar::new(),
        }))
    }
}

#[must_use = "retain until the CPU has stopped using this hardware root"]
pub struct TlbLease<I: TlbInterrupt> {
    owner: Arc<Inner<I>>,
    registration: Registration,
    mm: Option<u64>,
}
impl<I: TlbInterrupt> TlbLease<I> {
    /// Resolve a deferred private store after dropping the backend's page
    /// table shard. Only the current stopped walker may revoke this leaf.
    ///
    /// # Safety
    /// This lease must belong to the actual TLB domain of the executing
    /// CPU. All other users register under the same mm gate. The caller
    /// must service pending invalidations before returning to user mode.
    pub unsafe fn retry_private_write(
        &self,
        task: &crate::HardwareFault<'_>,
        error: &crate::MemoryError,
        allocate: impl FnOnce(&[u8]) -> Result<Arc<dyn crate::HardwareStorage>, crate::MemoryError>,
    ) -> Result<bool, crate::MemoryError> {
        let crate::MemoryError::Pending(fault) = error else {
            return Ok(false);
        };
        if self.mm != Some(task.mm().identity) {
            return Ok(false);
        }
        task.complete_hosted_fork(
            fault,
            || {
                self.owner
                    .walkers
                    .read()
                    .sole_registration(&self.registration)
            },
            allocate,
        )
    }

    /// KVM's changed-CR3 SET_SREGS installs a mandatory entry barrier.
    /// ARM transports must execute their EL1 TLBI before acknowledgement.
    pub fn acknowledge(&self, generation: u64) {
        self.registration.acknowledge(generation);
        self.owner.notify();
    }
}
impl<I: TlbInterrupt> Drop for TlbLease<I> {
    fn drop(&mut self) {
        let removed = self.owner.walkers.write().unregister(&self.registration);
        if removed {
            self.owner.notify();
        }
    }
}

impl<I: TlbInterrupt> TlbDomain<I> {
    /// Enter the active mm under its installation gate. A concurrent COW
    /// cannot miss a new user between checking the walker set and revoking
    /// the old leaf. The transport must flush before its first user entry.
    pub fn register_mm(&self, mm: &crate::Mm, slot: usize, cpu: &Arc<I>) -> TlbLease<I> {
        let _root = mm.hosted_root();
        let mut lease = self.register(slot, cpu);
        lease.mm = Some(mm.identity);
        lease
    }
    pub fn register(&self, slot: usize, cpu: &Arc<I>) -> TlbLease<I> {
        let (registration, replaced) = self.0.walkers.write().register(slot, cpu);
        if replaced {
            self.notify();
        }
        TlbLease {
            owner: self.0.clone(),
            registration,
            mm: None,
        }
    }
    pub fn notify(&self) {
        self.0.notify();
    }
    pub fn request_peers(
        &self,
        issuer: Option<usize>,
        generation: u64,
    ) -> Result<Pending<I>, I::Error> {
        let snapshot = self.0.walkers.read().snapshot(issuer, generation);
        snapshot.issue()
    }
    pub fn wait_peers(
        &self,
        peers: &Pending<I>,
        mut service: impl FnMut() -> Result<(), I::Error>,
    ) -> Result<(), I::Error> {
        loop {
            // Mutually faulting writers must service their own flush outside
            // both locks. Pair the final check and sleep with notify().
            service()?;
            let mut wait = self.0.wait.lock();
            if peers.complete() {
                return Ok(());
            }
            self.0.changed.wait(&mut wait);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::{convert::Infallible, time::Duration};
    use std::sync::mpsc;
    use trames_execution::run_request::Requests;
    use trames_shared::prelude::*;
    #[test]
    fn joined_edits_visit_installed_blocks_once_without_materializing_holes() {
        const BLOCK: u64 = 1 << 21;
        let shards: [Mutex<HashMap<u64, u64>>; 4] = core::array::from_fn(|_| Mutex::default());
        let end = 1u64 << 46;
        let keys = [0, 1, 3, 4, end / BLOCK - 1];
        for key in keys {
            shards[key as usize % 4].lock().insert(key, 0);
        }
        let apply = |ranges: &[core::ops::Range<u64>]| {
            visit_table_edits(&shards, BLOCK, ranges, |s| s, |hits| *hits += 1);
            assert_eq!(
                shards.iter().map(|s| s.lock().len()).sum::<usize>(),
                keys.len()
            );
            keys.map(|key| shards[key as usize % 4].lock()[&key])
        };
        assert_eq!(apply(&[]), [0; 5]);
        assert_eq!(
            apply(&[0..1, 3..5, BLOCK - 1..BLOCK + 1, 2 * BLOCK..3 * BLOCK]),
            [1, 1, 0, 0, 0]
        );
        assert_eq!(apply(&[4 * BLOCK..end, 1..BLOCK]), [2, 1, 0, 1, 1]);
        assert_eq!(
            apply(&[2 * BLOCK..3 * BLOCK, 3 * BLOCK..4 * BLOCK]),
            [2, 1, 1, 1, 1]
        );
    }

    #[derive(Default)]
    struct Cpu(Requests);
    impl TlbInterrupt for Cpu {
        type Error = Infallible;
        fn request_tlb(&self) -> Result<bool, Self::Error> {
            Ok(self.0.request_tlb())
        }
        fn running(&self) -> bool {
            self.0.running()
        }
    }
    #[test]
    fn a_cow_retry_needs_the_exact_walker_and_completes_a_failed_withdrawal() {
        use crate::hardware_shared::tests::{anonymous_storage, explicit_resident};
        use crate::{
            Access, CpuMemory, ExecutionState, MappingWithdrawal, Memory, MemoryError, Permissions,
            PAGE_SIZE,
        };
        const BASE: u64 = 0x20000;
        #[derive(Default)]
        struct State(Mutex<Vec<u64>>);
        impl ExecutionState for State {
            fn invalidate_instructions(&self) {}
            fn concurrent_mappings(&self) -> bool {
                true
            }
            fn invalidate_mappings(
                &self,
                ranges: &[core::ops::Range<u64>],
            ) -> Result<MappingWithdrawal, MemoryError> {
                assert_eq!(ranges, core::slice::from_ref(&(BASE..BASE + PAGE_SIZE)));
                self.0.lock().push(1);
                Ok(2.into())
            }
            fn complete_mapping_edit(&self, generation: u64) -> Result<(), MemoryError> {
                self.0.lock().push(generation);
                Ok(())
            }
        }
        let mut parent = Memory::default();
        parent.map(BASE, PAGE_SIZE, Permissions::RW).unwrap();
        parent.write_array(BASE, [29]).unwrap();
        let mut child = parent.try_fork().unwrap();
        let state = child
            .get_or_init_execution_state(|| Ok(Arc::new(State::default())))
            .unwrap();
        let mut task = child.task_memory().unwrap();
        let original = explicit_resident(task.mm(), BASE, Access::Read).unwrap();
        let fault = explicit_resident(task.mm(), BASE, Access::Write)
            .err()
            .unwrap();
        let MemoryError::Pending(wait) = &fault else {
            panic!("expected COW");
        };
        let domain = TlbDomain::default();
        let cpu = Arc::new(Cpu::default());
        let stale = domain.register_mm(task.mm(), 1, &cpu);
        let current = domain.register_mm(task.mm(), 1, &cpu);
        let peer = domain.register_mm(task.mm(), 2, &cpu);
        // SAFETY: no CPU is running. Neither the replaced registration,
        // a peer nor another reader can permit a private translation.
        unsafe {
            assert!(!current
                .retry_private_write(&task.fault(), &fault, |_| unreachable!())
                .unwrap());
            drop(peer);
            assert!(!stale
                .retry_private_write(&task.fault(), &fault, |_| unreachable!())
                .unwrap());
            let reader = task.mm().hosted_root();
            assert!(!current
                .retry_private_write(&task.fault(), &fault, |_| unreachable!())
                .unwrap());
            drop(reader);
            assert!(state.0.lock().is_empty());
            assert_eq!(
                current.retry_private_write(&task.fault(), &fault, |_| Err(MemoryError::Limit)),
                Err(MemoryError::Limit)
            );
            assert!(!wait.wait.ready());
            assert_eq!(*state.0.lock(), [1, 2]);
            assert!(current
                .retry_private_write(&task.fault(), &fault, |source| anonymous_storage(Some(
                    source
                )))
                .unwrap());
            assert!(wait.wait.ready());
            assert_eq!(*state.0.lock(), [1, 2, 1, 2]);
        }
        task.write_array(BASE, [71]).unwrap();
        drop((current, task));
        child.publish_joined().unwrap();
        assert_eq!(child.read_array::<1>(BASE), Ok([71]));
        assert_eq!(parent.read_array::<1>(BASE), Ok([29]));
        // SAFETY: original remains pinned by this read-only export.
        assert_eq!(unsafe { *original.owner.pointer() }, 29);
    }

    #[test]
    fn only_running_unacknowledged_peers_are_waited_but_stopped_peers_keep_the_barrier() {
        let domain = TlbDomain::default();
        let cpus: Vec<_> = (0..4).map(|_| Arc::new(Cpu::default())).collect();
        let leases: Vec<_> = cpus
            .iter()
            .enumerate()
            .map(|(i, cpu)| domain.register(i, cpu))
            .collect();
        let _issuer = cpus[0].0.enter().unwrap();
        let _active = cpus[1].0.enter().unwrap();
        let _already = cpus[3].0.enter().unwrap();
        leases[3].acknowledge(8);
        let peers = domain.request_peers(Some(0), 8).unwrap();
        assert_eq!(peers.len(), 1);
        assert!(!cpus[0].0.take_tlb());
        assert!(cpus[1].0.take_tlb());
        assert!(cpus[2].0.enter().is_none());
        assert!(cpus[2].0.take_tlb());
        assert!(cpus[2].0.enter().is_some());
        assert!(!cpus[3].0.take_tlb());
    }
    #[test]
    fn acknowledgement_cannot_be_lost_between_predicate_check_and_wait() {
        let domain = Arc::new(TlbDomain::default());
        let cpu = Arc::new(Cpu::default());
        let _running = cpu.0.enter().unwrap();
        let lease = domain.register(1, &cpu);
        let peers = domain.request_peers(Some(0), 7).unwrap();
        let (ready, began) = mpsc::channel();
        let (done, ended) = mpsc::channel();
        let worker = {
            let domain = domain.clone();
            std::thread::spawn(move || {
                let mut ready = Some(ready);
                domain
                    .wait_peers(&peers, || {
                        assert!(
                            domain.0.wait.try_lock().is_some(),
                            "flush callback runs outside wait custody"
                        );
                        if let Some(ready) = ready.take() {
                            ready.send(()).unwrap();
                        }
                        Ok(())
                    })
                    .unwrap();
                done.send(()).unwrap();
            })
        };
        began.recv_timeout(Duration::from_secs(2)).unwrap();
        lease.acknowledge(7);
        let result = ended.recv_timeout(Duration::from_secs(2));
        // Keep a failed test bounded without abandoning a blocked test thread.
        drop(lease);
        worker.join().unwrap();
        result.unwrap();
    }
    #[test]
    fn detached_cpu_running_another_mm_cannot_delay_the_original_domain() {
        let domain = TlbDomain::default();
        let old = Arc::new(Cpu::default());
        let _old_run = old.0.enter().unwrap();
        let lease = domain.register(1, &old);
        let peers = domain.request_peers(Some(0), 9).unwrap();
        drop(lease);
        let replacement = Arc::new(Cpu::default());
        let _new_run = replacement.0.enter().unwrap();
        let _new = domain.register(1, &replacement);
        domain.wait_peers(&peers, || Ok(())).unwrap();
        assert!(
            !replacement.0.take_tlb(),
            "old-domain request never belongs to the new CPU"
        );
    }
    #[test]
    fn expired_registry_leases_are_not_native_cancellation_authority() {
        let domain = TlbDomain::default();
        let cpu = Arc::new(Cpu::default());
        let _lease = domain.register(1, &cpu);
        drop(cpu);
        assert!(domain.request_peers(Some(0), 1).unwrap().is_empty());
    }

    #[test]
    fn replacement_wakes_waiters_before_the_old_destructor_runs() {
        let domain = Arc::new(TlbDomain::default());
        let cpu = Arc::new(Cpu::default());
        let _running = cpu.0.enter().unwrap();
        let old = domain.register(4096, &cpu);
        let peers = domain.request_peers(None, 8).unwrap();
        let (ready, began) = mpsc::sync_channel(1);
        let (done, ended) = mpsc::channel();
        let worker = {
            let domain = domain.clone();
            std::thread::spawn(move || {
                domain
                    .wait_peers(&peers, || {
                        assert!(domain.0.walkers.try_write().is_some());
                        let _ = ready.try_send(());
                        Ok(())
                    })
                    .unwrap();
                done.send(()).unwrap();
            })
        };
        began.recv_timeout(Duration::from_secs(2)).unwrap();
        let new = domain.register(4096, &cpu);
        ended.recv_timeout(Duration::from_secs(2)).unwrap();
        worker.join().unwrap();
        old.acknowledge(10);
        drop(old);
        let peers = domain.request_peers(None, 9).unwrap();
        assert!(!peers.complete());
        new.acknowledge(9);
        assert!(peers.complete());
    }
}
