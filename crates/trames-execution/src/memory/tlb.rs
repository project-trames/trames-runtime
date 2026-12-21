// SPDX-License-Identifier: GPL-3.0-or-later
//! Per-address-space hardware walkers. The address space owns membership.
//! Take the snapshot under membership custody and release it before issuing
//! native requests. A pending batch retains its exact registration identities
//! across a scheduler handoff, including reuse of the same CPU and slot.
extern crate alloc;
use alloc::{
    collections::BTreeMap,
    sync::{Arc, Weak},
    vec::Vec,
};
use core::sync::atomic::{
    AtomicBool, AtomicU64,
    Ordering::{Acquire, Release},
};

/// A stopped CPU must latch this request and flush before it may walk the
/// user root again. Running is a nonblocking observation of run admission.
pub trait TlbInterrupt: Send + Sync {
    type Error;
    fn request_tlb(&self) -> Result<bool, Self::Error>;
    fn running(&self) -> bool;
}

struct Epoch {
    acknowledged: AtomicU64,
    detached: AtomicBool,
}
impl Epoch {
    fn complete(&self, generation: u64) -> bool {
        self.acknowledged.load(Acquire) >= generation || self.detached.load(Acquire)
    }
}

#[must_use = "retain until native detachment, then unregister from this address space"]
pub struct Registration {
    slot: usize,
    epoch: Arc<Epoch>,
}
impl Registration {
    /// The CPU has invalidated translations through this generation, or
    /// installed a mandatory hardware entry barrier. Exit alone is insufficient.
    pub fn acknowledge(&self, generation: u64) {
        self.epoch.acknowledged.fetch_max(generation, Release);
    }
}

struct Walker<I> {
    cpu: Weak<I>,
    epoch: Arc<Epoch>,
}

/// Sparse, proportional to live attachments. Edits and snapshots can allocate
/// and must not be performed inside a preemption-disabled spin gate.
pub struct Registry<I> {
    cpus: BTreeMap<usize, Walker<I>>,
}
impl<I> Default for Registry<I> {
    fn default() -> Self {
        Self {
            cpus: BTreeMap::new(),
        }
    }
}
impl<I: TlbInterrupt> Registry<I> {
    /// Native slot ownership is exclusive. Recycling a slot already proves
    /// the previous walker stopped using its root, even when its destructor
    /// has not reached registry cleanup yet. Wake any old waiters on reuse.
    pub fn register(&mut self, slot: usize, cpu: &Arc<I>) -> (Registration, bool) {
        let epoch = Arc::new(Epoch {
            acknowledged: AtomicU64::new(0),
            detached: AtomicBool::new(false),
        });
        let walker = Walker {
            cpu: Arc::downgrade(cpu),
            epoch: epoch.clone(),
        };
        let replaced = self.cpus.insert(slot, walker);
        if let Some(old) = &replaced {
            old.epoch.detached.store(true, Release);
        }
        (Registration { slot, epoch }, replaced.is_some())
    }

    /// A recycled slot must not give its predecessor exclusive custody.
    pub fn sole_registration(&self, registration: &Registration) -> bool {
        self.cpus.len() == 1
            && self
                .cpus
                .get(&registration.slot)
                .is_some_and(|w| Arc::ptr_eq(&w.epoch, &registration.epoch))
    }

    /// Called only after native detachment. Late cleanup cannot remove a
    /// later attachment even when its interrupt handle is identical.
    pub fn unregister(&mut self, registration: &Registration) -> bool {
        if self
            .cpus
            .get(&registration.slot)
            .is_none_or(|w| !Arc::ptr_eq(&w.epoch, &registration.epoch))
        {
            return false;
        }
        self.cpus.remove(&registration.slot);
        registration.epoch.detached.store(true, Release);
        true
    }

    /// None addresses all walkers, including a legitimate highest slot ID.
    pub fn snapshot(&self, issuer: Option<usize>, generation: u64) -> Snapshot<I> {
        let peers = self
            .cpus
            .iter()
            .filter_map(|(&slot, w)| {
                if Some(slot) == issuer || w.epoch.complete(generation) {
                    return None;
                }
                Some(Peer {
                    cpu: w.cpu.upgrade()?,
                    epoch: w.epoch.clone(),
                })
            })
            .collect();
        Snapshot { peers, generation }
    }
}

struct Peer<I> {
    cpu: Arc<I>,
    epoch: Arc<Epoch>,
}

#[must_use]
pub struct Snapshot<I> {
    peers: Vec<Peer<I>>,
    generation: u64,
}
impl<I: TlbInterrupt> Snapshot<I> {
    /// Reuse the snapshot allocation. Even if one cancellation fails, latch
    /// the barrier for every remaining peer and return the original error.
    pub fn issue(mut self) -> Result<Pending<I>, I::Error> {
        let mut failure = None;
        self.peers.retain(|peer| {
            if peer.epoch.complete(self.generation) {
                return false;
            }
            match peer.cpu.request_tlb() {
                Ok(running) => running,
                Err(error) => {
                    failure.get_or_insert(error);
                    false
                }
            }
        });
        if let Some(error) = failure {
            return Err(error);
        }
        Ok(Pending(self))
    }
}

#[must_use = "reclaim old page tables only after completion"]
pub struct Pending<I>(Snapshot<I>);
impl<I: TlbInterrupt> Pending<I> {
    pub fn len(&self) -> usize {
        self.0.peers.len()
    }
    pub fn is_empty(&self) -> bool {
        self.0.peers.is_empty()
    }
    /// Check after subscribing to the owner's state changes. A stopped peer
    /// cannot reenter past its pending barrier. No membership lock or numeric
    /// slot lookup is needed on this path.
    pub fn complete(&self) -> bool {
        self.0
            .peers
            .iter()
            .all(|peer| peer.epoch.complete(self.0.generation) || !peer.cpu.running())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run_request::Requests;

    #[derive(Default)]
    struct Cpu(Requests, Option<usize>);
    impl TlbInterrupt for Cpu {
        type Error = usize;
        fn request_tlb(&self) -> Result<bool, usize> {
            let running = self.0.request_tlb();
            self.1.map_or(Ok(running), Err)
        }
        fn running(&self) -> bool {
            self.0.running()
        }
    }

    #[test]
    fn sparse_walkers_have_no_mask_limit_or_reserved_broadcast_slot() {
        let mut registry = Registry::default();
        let cpus: Vec<_> = (0..130).map(|_| Arc::new(Cpu::default())).collect();
        let _runs: Vec<_> = cpus.iter().map(|cpu| cpu.0.enter().unwrap()).collect();
        let leases: Vec<_> = cpus
            .iter()
            .enumerate()
            .map(|(i, cpu)| registry.register(usize::MAX - i * 4096, cpu).0)
            .collect();
        let pending = registry.snapshot(None, 6).issue().unwrap();
        assert_eq!(pending.len(), cpus.len());
        for lease in &leases[1..] {
            lease.acknowledge(7);
            lease.acknowledge(5);
        }
        assert!(!pending.complete());
        assert!(registry
            .snapshot(Some(usize::MAX), 7)
            .issue()
            .unwrap()
            .is_empty());
        assert!(registry.unregister(&leases[0]));
        assert!(pending.complete());
        for lease in &leases[1..] {
            assert!(registry.unregister(lease));
        }
    }

    #[test]
    fn old_snapshot_and_late_ack_do_not_target_a_reused_interrupt() {
        let mut registry = Registry::default();
        let cpu = Arc::new(Cpu::default());
        let _run = cpu.0.enter().unwrap();
        let (old, _) = registry.register(5, &cpu);
        let before = registry.snapshot(None, 2);
        let (new, replaced) = registry.register(5, &cpu);
        assert!(replaced && before.issue().unwrap().is_empty());
        assert!(!cpu.0.take_tlb());
        let pending = registry.snapshot(None, 3).issue().unwrap();
        old.acknowledge(u64::MAX);
        assert!(!registry.unregister(&old));
        assert!(!pending.complete());
        assert!(registry.unregister(&new));
        assert!(pending.complete());
    }

    #[test]
    fn first_native_error_is_returned_after_latching_every_peer() {
        let mut registry = Registry::default();
        let cpus = [Some(17), Some(23), None].map(|e| Arc::new(Cpu(Requests::default(), e)));
        let _runs = cpus.each_ref().map(|c| c.0.enter().unwrap());
        let leases: Vec<_> = cpus
            .iter()
            .enumerate()
            .map(|(i, cpu)| registry.register(i, cpu).0)
            .collect();
        assert!(matches!(registry.snapshot(None, 2).issue(), Err(17)));
        for (cpu, lease) in cpus.iter().zip(&leases) {
            assert!(cpu.0.take_tlb());
            assert!(registry.unregister(lease));
        }
    }
}
