// SPDX-License-Identifier: GPL-3.0-or-later
//! Demand-driven physical interruption. A separate object mutex owns
//! queue -> preemption lock order publishes assignment demand and host deadlines.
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
pub(super) struct Slots {
    running: [Option<Running>; 32],
    armed_deadline: Option<Instant>,
}
impl Default for Slots {
    fn default() -> Self {
        Self {
            running: std::array::from_fn(|_| None),
            armed_deadline: None,
        }
    }
}
impl Slots {
    pub fn bind(&mut self, slot: usize, began: Instant, interrupt: Arc<dyn ExecutionInterrupt>) {
        assert!(self.running[slot]
            .replace(Running {
                began,
                interrupt,
                requested: false
            })
            .is_none());
    }
    pub fn unbind(&mut self, slot: usize) {
        self.running[slot] = None;
    }
    pub fn live(&self) -> u64 {
        self.running.iter().enumerate().fold(0, |mask, (slot, r)| {
            mask | if r.is_some() { 1 << slot } else { 0 }
        })
    }
    fn requested(&self) -> u64 {
        self.running.iter().enumerate().fold(0, |mask, (slot, r)| {
            mask | if r.as_ref().is_some_and(|r| r.requested) {
                1 << slot
            } else {
                0
            }
        })
    }
    fn candidates(&self, ready: impl Iterator<Item = u64>, active: u64) -> u64 {
        // Idle capacity and an already requested return each cover one waiter.
        let mut available = active & (!self.live() | self.requested());
        let mut chosen = 0;
        for affinity in ready {
            let free = affinity & available;
            if free != 0 {
                available &= !(1 << free.trailing_zeros());
                continue;
            }
            let candidate = self
                .running
                .iter()
                .enumerate()
                .filter_map(|(slot, r)| {
                    let r = r.as_ref()?;
                    (affinity & active & (1 << slot) != 0
                        && chosen & (1 << slot) == 0
                        && !r.requested)
                        .then_some((slot, r.began))
                })
                .min_by_key(|&(_, began)| began);
            if let Some((slot, _)) = candidate {
                chosen |= 1 << slot;
            }
        }
        chosen
    }
    /// Earliest physical return actually needed. This pure planning pass neither
    /// reads the clock nor interrupts a CPU, and allocates no temporary queue.
    pub fn deadline(
        &self,
        ready: impl Iterator<Item = u64>,
        active: u64,
        maintenance: Option<Instant>,
    ) -> Option<Instant> {
        let candidates = self.candidates(ready, active);
        let quantum = Duration::from_nanos(trames_kernel::scheduling::FAIR_QUANTUM_NS);
        self.running
            .iter()
            .enumerate()
            .filter(|(slot, _)| candidates & (1 << slot) != 0)
            .map(|(_, r)| r.as_ref().unwrap().began + quantum)
            .chain(
                maintenance.filter(|_| {
                    active != 0 && self.live() & active == active && self.requested() == 0
                }),
            )
            .min()
    }
    /// A pending socket notification stands in for its earlier deadline until
    /// the owner recomputes/rearms under this same queue mutex. Later or removed
    /// demand needs no socket write; the earlier wake may simply be harmless.
    pub fn wake_if_earlier(&mut self, needed: Option<Instant>) -> bool {
        if let Some(at) = needed.filter(|at| self.armed_deadline.is_none_or(|armed| *at < armed)) {
            self.armed_deadline = Some(at);
            true
        } else {
            false
        }
    }
    pub fn arm(&mut self, deadline: Option<Instant>) {
        self.armed_deadline = deadline;
    }
    pub fn oldest(&self, active: u64) -> Option<usize> {
        self.running
            .iter()
            .enumerate()
            .filter(|(slot, _)| active & (1 << slot) != 0)
            .filter_map(|(slot, r)| r.as_ref().map(|r| (slot, r.began)))
            .min_by_key(|(_, began)| *began)
            .map(|(slot, _)| slot)
    }
    pub fn service(
        &mut self,
        now: Instant,
        ready: impl Iterator<Item = u64>,
        active: u64,
        maintenance: Option<usize>,
        exits: &mut super::ExitRequests,
    ) -> Option<Instant> {
        let mut candidates = self.candidates(ready, active);
        let quantum = Duration::from_nanos(trames_kernel::scheduling::FAIR_QUANTUM_NS);
        let mut next = None;
        while candidates != 0 {
            let slot = candidates.trailing_zeros() as usize;
            candidates &= candidates - 1;
            let r = self.running[slot].as_mut().unwrap();
            let at = r.began + quantum;
            if at <= now {
                r.requested = true;
                exits.push(super::ExecutionRequest::Control(r.interrupt.clone()));
            } else {
                next = Some(next.map_or(at, |old: Instant| old.min(at)));
            }
        }
        if let Some(slot) = maintenance
            .filter(|_| active != 0 && self.live() & active == active && self.requested() == 0)
        {
            if let Some(r) = self.running.get_mut(slot).and_then(Option::as_mut) {
                r.requested = true;
                exits.push(super::ExecutionRequest::Control(r.interrupt.clone()));
            }
        }
        next
    }
}
