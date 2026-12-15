// SPDX-License-Identifier: GPL-3.0-or-later
//! Per-mm hardware walker acknowledgements, separate from software byte loans.
use alloc::{sync::Arc, sync::Weak};
use core::{
    sync::atomic::AtomicU64, sync::atomic::Ordering::Acquire, sync::atomic::Ordering::Release,
};
use parking_lot::{Condvar, Mutex, RwLock};
use trames_shared::prelude::*;

/// Native cancellation stays in the transport. A stopped CPU must retain the
/// TLB request and cannot enter its user root before an actual invalidation.
pub trait TlbInterrupt: Send + Sync {
    type Error;
    fn request_tlb(&self) -> Result<bool, Self::Error>;
    fn running(&self) -> bool;
}

/// Registered on mm switches, never on ordinary guest accesses. Callers detach
/// and invalidate a previous root before unregistering its CPU. Acknowledgement
/// requires native invalidation, or a kernel-enforced invalidation barrier
/// before any subsequent guest walk. A native exit/cancellation alone is not
/// such a barrier. KVM's changed-CR3 SET_SREGS path installs this mandatory
/// kernel entry barrier; ARM transports must execute their EL1 TLBI instead.
pub struct TlbDomain<I: TlbInterrupt> {
    cpus: RwLock<[Weak<I>; 64]>,
    acknowledgements: [AtomicU64; 64],
    wait: Mutex<()>,
    changed: Condvar,
}
impl<I: TlbInterrupt> Default for TlbDomain<I> {
    fn default() -> Self {
        Self {
            cpus: RwLock::new(core::array::from_fn(|_| Weak::new())),
            acknowledgements: core::array::from_fn(|_| AtomicU64::new(0)),
            wait: Mutex::new(()),
            changed: Condvar::new(),
        }
    }
}
impl<I: TlbInterrupt> TlbDomain<I> {
    pub fn register(&self, slot: usize, interrupt: &Arc<I>) {
        self.cpus.write()[slot] = Arc::downgrade(interrupt);
    }
    pub fn unregister(&self, slot: usize) {
        self.cpus.write()[slot] = Weak::new();
        self.notify();
    }
    pub fn acknowledge(&self, slot: usize, generation: u64) {
        self.acknowledgements[slot].store(generation, Release);
        self.notify();
    }
    pub fn notify(&self) {
        let _wait = self.wait.lock();
        self.changed.notify_all();
    }
    pub fn request_peers(
        &self,
        slot: usize,
        generation: u64,
    ) -> Result<Vec<(usize, Arc<I>)>, I::Error> {
        let peers: Vec<_> = self
            .cpus
            .read()
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != slot)
            .filter_map(|(i, weak)| weak.upgrade().map(|cpu| (i, cpu)))
            .collect();
        let mut running = Vec::new();
        for (i, cpu) in peers {
            if self.acknowledgements[i].load(Acquire) < generation && cpu.request_tlb()? {
                running.push((i, cpu));
            }
        }
        Ok(running)
    }
    pub fn wait_peers(
        &self,
        peers: &[(usize, Arc<I>)],
        generation: u64,
        mut service: impl FnMut() -> Result<(), I::Error>,
    ) -> Result<(), I::Error> {
        let mut wait = self.wait.lock();
        loop {
            drop(wait);
            service()?;
            wait = self.wait.lock();
            // A stopped peer's latched TLB bit forbids native reentry. Mutually
            // faulting writers can service their own flush outside this mutex.
            let registered = self.cpus.read();
            let complete = peers.iter().all(|(i, cpu)| {
                self.acknowledgements[*i].load(Acquire) >= generation
                    || !cpu.running()
                    || registered[*i]
                        .upgrade()
                        .is_none_or(|current| !Arc::ptr_eq(&current, cpu))
            });
            drop(registered);
            // Leaving this registry proves old-root detachment, even if the
            // same CPU is now running another mm. It cannot hold this mm up.
            if complete {
                return Ok(());
            }
            self.changed.wait(&mut wait);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::{convert::Infallible, time::Duration};
    use std::sync::mpsc;
    use trames_execution::run_request::Requests;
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
        for (i, cpu) in cpus.iter().enumerate() {
            domain.register(i, cpu);
        }
        let _issuer = cpus[0].0.enter().unwrap();
        let _active = cpus[1].0.enter().unwrap();
        let _already = cpus[3].0.enter().unwrap();
        domain.acknowledge(3, 8);
        let peers = domain.request_peers(0, 8).unwrap();
        assert_eq!(peers.iter().map(|(i, _)| *i).collect::<Vec<_>>(), vec![1]);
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
        domain.register(1, &cpu);
        let peers = domain.request_peers(0, 7).unwrap();
        let (ready, began) = mpsc::channel();
        let (done, ended) = mpsc::channel();
        let worker = {
            let domain = domain.clone();
            std::thread::spawn(move || {
                let mut ready = Some(ready);
                domain
                    .wait_peers(&peers, 7, || {
                        assert!(
                            domain.wait.try_lock().is_some(),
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
        domain.acknowledge(1, 7);
        let result = ended.recv_timeout(Duration::from_secs(2));
        // Keep a failed test bounded without abandoning a blocked test thread.
        domain.unregister(1);
        worker.join().unwrap();
        result.unwrap();
    }
    #[test]
    fn detached_cpu_running_another_mm_cannot_delay_the_original_domain() {
        let domain = TlbDomain::default();
        let old = Arc::new(Cpu::default());
        let _old_run = old.0.enter().unwrap();
        domain.register(1, &old);
        let peers = domain.request_peers(0, 9).unwrap();
        domain.unregister(1);
        let replacement = Arc::new(Cpu::default());
        let _new_run = replacement.0.enter().unwrap();
        domain.register(1, &replacement);
        domain.wait_peers(&peers, 9, || Ok(())).unwrap();
        assert!(
            !replacement.0.take_tlb(),
            "old-domain request never belongs to the new CPU"
        );
    }
    #[test]
    fn expired_registry_leases_are_not_native_cancellation_authority() {
        let domain = TlbDomain::default();
        let cpu = Arc::new(Cpu::default());
        domain.register(1, &cpu);
        drop(cpu);
        assert!(domain.request_peers(0, 1).unwrap().is_empty());
    }
}
