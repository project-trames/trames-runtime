// SPDX-License-Identifier: GPL-3.0-or-later
//! Hosted blocking adapter. Registration, interrupt selection and completion
//! belong to the same no_std walker registry used by the kernel.
use alloc::sync::Arc;
use parking_lot::{Condvar, Mutex, RwLock};
use trames_execution::memory::tlb::{Pending, Registration, Registry, TlbInterrupt};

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
}
impl<I: TlbInterrupt> TlbLease<I> {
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
    pub fn register(&self, slot: usize, cpu: &Arc<I>) -> TlbLease<I> {
        let (registration, replaced) = self.0.walkers.write().register(slot, cpu);
        if replaced {
            self.notify();
        }
        TlbLease {
            owner: self.0.clone(),
            registration,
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
