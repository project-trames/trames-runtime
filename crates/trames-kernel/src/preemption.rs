// SPDX-License-Identifier: GPL-3.0-or-later
//! Demand-driven preemption. The caller provides clock readings and owns
//! any interrupt tokens. Select exits under queue custody, dispatch later.
use core::{ops::Add, time::Duration};

struct Running<T, I> {
    began: T,
    interrupt: I,
    requested: bool,
}
pub struct Slots<T, I> {
    running: [Option<Running<T, I>>; 32],
    armed_deadline: Option<T>,
}
impl<T, I> Default for Slots<T, I> {
    fn default() -> Self {
        Self {
            running: core::array::from_fn(|_| None),
            armed_deadline: None,
        }
    }
}
impl<T: Copy + Ord + Add<Duration, Output = T>, I> Slots<T, I> {
    pub fn bind(&mut self, slot: usize, began: T, interrupt: I) {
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
        maintenance: Option<T>,
    ) -> Option<T> {
        let candidates = self.candidates(ready, active);
        let quantum = Duration::from_nanos(crate::placement::FAIR_QUANTUM_NS);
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
    /// A pending timer notification stands in for its earlier deadline until
    /// the owner recomputes/rearms under this same queue mutex. Later or removed
    /// demand needs no new notification; the earlier wake may simply be harmless.
    pub fn wake_if_earlier(&mut self, needed: Option<T>) -> bool {
        if let Some(at) = needed.filter(|at| self.armed_deadline.is_none_or(|armed| *at < armed)) {
            self.armed_deadline = Some(at);
            true
        } else {
            false
        }
    }
    pub fn arm(&mut self, deadline: Option<T>) {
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
    /// The callback collects requested returns. It must not interrupt a
    /// processor or reenter the queue before the caller releases its locks.
    pub fn service(
        &mut self,
        now: T,
        ready: impl Iterator<Item = u64>,
        active: u64,
        maintenance: Option<usize>,
        mut select: impl FnMut(&I),
    ) -> Option<T> {
        let mut candidates = self.candidates(ready, active);
        let quantum = Duration::from_nanos(crate::placement::FAIR_QUANTUM_NS);
        let mut next = None;
        while candidates != 0 {
            let slot = candidates.trailing_zeros() as usize;
            candidates &= candidates - 1;
            let r = self.running[slot].as_mut().unwrap();
            let at = r.began + quantum;
            if at <= now {
                r.requested = true;
                select(&r.interrupt);
            } else {
                next = Some(next.map_or(at, |old: T| old.min(at)));
            }
        }
        if let Some(slot) = maintenance
            .filter(|_| active != 0 && self.live() & active == active && self.requested() == 0)
        {
            if let Some(r) = self.running.get_mut(slot).and_then(Option::as_mut) {
                r.requested = true;
                select(&r.interrupt);
            }
        }
        next
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;

    #[test]
    fn local_ticks_and_slot_ids_need_no_host_clock_or_interrupt() {
        let mut slots = Slots::default();
        let quantum = Duration::from_nanos(crate::placement::FAIR_QUANTUM_NS);
        let later = Duration::from_nanos(12);
        slots.bind(0, later, 7);
        slots.bind(1, Duration::ZERO, 8);
        let mut exits = Vec::new();
        assert_eq!(slots.deadline([3].into_iter(), 3, None), Some(quantum));
        let next = slots.service(quantum, [3, 1].into_iter(), 3, None, |id| exits.push(*id));
        assert_eq!(exits, [8]);
        assert_eq!(next, Some(later + quantum));
        slots.service(quantum, [3].into_iter(), 3, Some(0), |id| exits.push(*id));
        assert_eq!(exits, [8]);
        slots.service(later + quantum, [3, 1].into_iter(), 3, None, |id| {
            exits.push(*id)
        });
        assert_eq!(exits, [8, 7]);
        slots.unbind(1);
        assert_eq!(slots.live(), 1);
    }
}
