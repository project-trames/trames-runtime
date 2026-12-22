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
    running: [Option<Running<T, I>>; crate::placement::CPU_BITS],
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
    /// Detach under the scheduler guard, release the backend after unlocking.
    #[must_use]
    pub fn unbind(&mut self, slot: usize) -> Option<I> {
        self.running[slot].take().map(|running| running.interrupt)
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
        let eligible = active & self.live() & !self.requested();
        if eligible == 0 {
            return 0;
        }
        let mut available = active & !eligible;
        let mut chosen = 0;
        for affinity in ready {
            let free = affinity & available;
            if free != 0 {
                available &= !(1 << free.trailing_zeros());
                continue;
            }
            let remaining = eligible & affinity & !chosen;
            if remaining == 0 {
                continue;
            }
            let candidate = self
                .running
                .iter()
                .enumerate()
                .filter_map(|(slot, r)| {
                    let r = r.as_ref()?;
                    (remaining & (1 << slot) != 0).then_some((slot, r.began))
                })
                .min_by_key(|&(_, began)| began);
            if let Some((slot, _)) = candidate {
                chosen |= 1 << slot;
                if chosen == eligible {
                    break;
                }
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
        assert_eq!(slots.unbind(1), Some(8));
        assert_eq!(slots.live(), 1);
    }

    #[test]
    fn saturation_skips_affinity_lookups_after_last_possible_interrupt() {
        let mut slots = Slots::default();
        let mut ids = Vec::new();
        for slot in 0..4 {
            slots.bind(slot, Duration::ZERO, slot);
        }
        let mut visited = 0;
        slots.service(
            Duration::from_secs(1),
            (0..4096).map(|_| {
                visited += 1;
                15
            }),
            15,
            None,
            |id| ids.push(*id),
        );
        assert_eq!(visited, 4);
        assert_eq!(ids, [0, 1, 2, 3]);
        let ready = core::iter::once_with(|| panic!("all exits already requested"));
        assert_eq!(slots.deadline(ready, 15, None), None);
        for slot in 0..4 {
            assert_eq!(slots.unbind(slot), Some(slot));
        }
    }
}
