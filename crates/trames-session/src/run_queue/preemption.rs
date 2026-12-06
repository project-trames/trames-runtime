// SPDX-License-Identifier: GPL-3.0-or-later
//! Demand-driven physical interruption. The existing queue mutex owns these
//! assignment tokens; no instruction-path clock, timer thread or guest scan.
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use trames_engine::ExecutionInterrupt;
struct Running {
    began: Instant,
    interrupt: Arc<dyn ExecutionInterrupt>,
    requested: bool,
}
pub(super) struct Slots([Option<Running>; 32]);
impl Default for Slots {
    fn default() -> Self {
        Self(std::array::from_fn(|_| None))
    }
}
impl Slots {
    pub fn bind(&mut self, slot: usize, began: Instant, interrupt: Arc<dyn ExecutionInterrupt>) {
        assert!(self.0[slot]
            .replace(Running {
                began,
                interrupt,
                requested: false
            })
            .is_none());
    }
    pub fn unbind(&mut self, slot: usize) {
        self.0[slot] = None;
    }
    pub fn live(&self) -> u64 {
        self.0.iter().enumerate().fold(0, |mask, (slot, running)| {
            mask | if running.is_some() { 1 << slot } else { 0 }
        })
    }
    pub fn service(
        &mut self,
        now: Instant,
        ready: impl Iterator<Item = u64>,
        active: u64,
        maintenance: bool,
    ) -> Option<Instant> {
        let live = self.live();
        let mut available = active & !live;
        // One already requested return can satisfy one queued task. Do not
        // interrupt all six busy CPUs for a single seventh runnable task.
        available |= self.0.iter().enumerate().fold(0, |mask, (slot, r)| {
            mask | if r.as_ref().is_some_and(|r| r.requested) {
                1 << slot
            } else {
                0
            }
        });
        let mut chosen = 0;
        let mut next = None;
        let quantum = Duration::from_nanos(trames_kernel::scheduling::FAIR_QUANTUM_NS);
        for affinity in ready {
            let free = affinity & available;
            if free != 0 {
                available &= !(1 << free.trailing_zeros());
                continue;
            }
            let candidate = self
                .0
                .iter()
                .enumerate()
                .filter_map(|(slot, r)| {
                    let r = r.as_ref()?;
                    (affinity & (1 << slot) != 0 && chosen & (1 << slot) == 0 && !r.requested)
                        .then_some((slot, r.began + quantum))
                })
                .min_by_key(|&(_, at)| at);
            if let Some((slot, at)) = candidate {
                chosen |= 1 << slot;
                if at <= now {
                    let r = self.0[slot].as_mut().unwrap();
                    r.requested = true;
                    r.interrupt.request_exit();
                } else {
                    next = Some(next.map_or(at, |old: Instant| old.min(at)));
                }
            }
        }
        if maintenance
            && active != 0
            && live & active == active
            && !self.0.iter().flatten().any(|r| r.requested)
        {
            if let Some(r) = self.0.iter_mut().flatten().min_by_key(|r| r.began) {
                r.requested = true;
                r.interrupt.request_exit();
            }
        }
        next
    }
}
