// SPDX-License-Identifier: GPL-3.0-or-later
//! Demand-driven preemption. The caller provides clock readings and owns
//! any interrupt tokens. Select exits under queue custody, dispatch later.
use crate::placement::CpuSet;
use alloc::boxed::Box;
use core::{ops::Add, time::Duration};

struct Running<T, I> {
    began: T,
    interrupt: I,
    requested: bool,
}
pub struct Slots<T, I> {
    running: Box<[Option<Running<T, I>>]>,
    armed_deadline: Option<T>,
}
impl<T, I> Slots<T, I> {
    pub fn new(cpus: usize) -> Self {
        Self {
            running: (0..cpus).map(|_| None).collect(),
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
    fn mask(&self, select: impl Fn(&Running<T, I>) -> bool) -> CpuSet {
        let mut result = CpuSet::default();
        for (slot, running) in self.running.iter().enumerate() {
            if running.as_ref().is_some_and(&select) {
                result.insert(slot);
            }
        }
        result
    }
    pub fn live(&self) -> CpuSet {
        self.mask(|_| true)
    }
    fn requested(&self) -> CpuSet {
        self.mask(|r| r.requested)
    }
    fn saturated(&self, active: &CpuSet) -> bool {
        !active.is_empty() && active.without(&self.live()).is_empty() && self.requested().is_empty()
    }
    fn candidates(&self, ready: impl Iterator<Item = CpuSet>, active: &CpuSet) -> CpuSet {
        // Idle capacity and an already requested return each cover one waiter.
        let eligible = active.intersection(&self.mask(|r| !r.requested));
        let mut chosen = CpuSet::default();
        if eligible.is_empty() {
            return chosen;
        }
        let mut available = active.without(&eligible);
        for affinity in ready {
            if let Some(slot) = affinity.intersection(&available).first() {
                available.remove(slot);
                continue;
            }
            let remaining = eligible.intersection(&affinity).without(&chosen);
            if let Some(slot) = self.oldest(&remaining) {
                chosen.insert(slot);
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
        ready: impl Iterator<Item = CpuSet>,
        active: &CpuSet,
        maintenance: Option<T>,
    ) -> Option<T> {
        let candidates = self.candidates(ready, active);
        let quantum = Duration::from_nanos(crate::placement::FAIR_QUANTUM_NS);
        self.running
            .iter()
            .enumerate()
            .filter(|(slot, _)| candidates.contains(*slot))
            .map(|(_, r)| r.as_ref().unwrap().began + quantum)
            .chain(maintenance.filter(|_| self.saturated(active)))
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
    pub fn oldest(&self, active: &CpuSet) -> Option<usize> {
        self.running
            .iter()
            .enumerate()
            .filter(|(slot, _)| active.contains(*slot))
            .filter_map(|(slot, r)| r.as_ref().map(|r| (slot, r.began)))
            .min_by_key(|(_, began)| *began)
            .map(|(slot, _)| slot)
    }
    /// The callback collects requested returns. It must not interrupt a
    /// processor or reenter the queue before the caller releases its locks.
    pub fn service(
        &mut self,
        now: T,
        ready: impl Iterator<Item = CpuSet>,
        active: &CpuSet,
        maintenance: Option<usize>,
        mut select: impl FnMut(&I),
    ) -> Option<T> {
        let candidates = self.candidates(ready, active);
        let quantum = Duration::from_nanos(crate::placement::FAIR_QUANTUM_NS);
        let mut next = None;
        for slot in candidates {
            let r = self.running[slot].as_mut().unwrap();
            let at = r.began + quantum;
            if at <= now {
                r.requested = true;
                select(&r.interrupt);
            } else {
                next = Some(next.map_or(at, |old: T| old.min(at)));
            }
        }
        if let Some(slot) = maintenance.filter(|_| self.saturated(active)) {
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
    fn high_slot_preempts_only_the_eligible_current_owner() {
        let mut slots = Slots::new(300);
        slots.bind(299, Duration::ZERO, 299);
        slots.bind(43, Duration::ZERO, 43);
        let mut selected = Vec::new();
        let active = slots.live();
        slots.service(
            Duration::from_secs(1),
            [CpuSet::one(299)].into_iter(),
            &active,
            None,
            |&id| selected.push(id),
        );
        assert_eq!(selected, [299]);
        assert_eq!(slots.unbind(299), Some(299));
        assert_eq!(slots.live(), CpuSet::one(43));
    }

    #[test]
    fn local_ticks_and_slot_ids_need_no_host_clock_or_interrupt() {
        let mut slots = Slots::new(4);
        let quantum = Duration::from_nanos(crate::placement::FAIR_QUANTUM_NS);
        let later = Duration::from_nanos(12);
        slots.bind(0, later, 7);
        slots.bind(1, Duration::ZERO, 8);
        let mut exits = Vec::new();
        assert_eq!(
            slots.deadline([3.into()].into_iter(), &3.into(), None),
            Some(quantum)
        );
        let next = slots.service(
            quantum,
            [3.into(), 1.into()].into_iter(),
            &3.into(),
            None,
            |id| exits.push(*id),
        );
        assert_eq!(exits, [8]);
        assert_eq!(next, Some(later + quantum));
        slots.service(quantum, [3.into()].into_iter(), &3.into(), Some(0), |id| {
            exits.push(*id)
        });
        assert_eq!(exits, [8]);
        slots.service(
            later + quantum,
            [3.into(), 1.into()].into_iter(),
            &3.into(),
            None,
            |id| exits.push(*id),
        );
        assert_eq!(exits, [8, 7]);
        assert_eq!(slots.unbind(1), Some(8));
        assert_eq!(slots.live(), 1);
    }

    #[test]
    fn saturation_skips_affinity_lookups_after_last_possible_interrupt() {
        let mut slots = Slots::new(4);
        let mut ids = Vec::new();
        for slot in 0..4 {
            slots.bind(slot, Duration::ZERO, slot);
        }
        let mut visited = 0;
        slots.service(
            Duration::from_secs(1),
            (0..4096).map(|_| {
                visited += 1;
                15.into()
            }),
            &15.into(),
            None,
            |id| ids.push(*id),
        );
        assert_eq!(visited, 4);
        assert_eq!(ids, [0, 1, 2, 3]);
        let ready = core::iter::once_with(|| panic!("all exits already requested"));
        assert_eq!(slots.deadline(ready, &15.into(), None), None);
        for slot in 0..4 {
            assert_eq!(slots.unbind(slot), Some(slot));
        }
    }
}
