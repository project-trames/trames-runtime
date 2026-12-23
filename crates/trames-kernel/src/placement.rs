// SPDX-License-Identifier: GPL-3.0-or-later
//! Ready queue policy shared by hosted workers and the freestanding kernel.
use alloc::vec::Vec;

use core::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use trames_shared::cpu_set::CpuMap;
pub use trames_shared::cpu_set::CpuSet;

/// Owned jobs live behind the individual CPU locks. Each CPU is the only
/// writer of its bit while holding that lock. These are scheduling hints,
/// not publication of a job or a substitute for locking its queue. A local
/// handoff has a running owner until both the wait and the new turn commit.
/// An idle/last-owner decision is made by the control path, after all such
/// owners return. That path cannot observe a transient empty scheduler.
pub struct Runnable {
    occupied: CpuMap,
    multiple: CpuMap,
    count: AtomicUsize,
}
impl Runnable {
    pub fn new(cpus: usize) -> Self {
        Self {
            occupied: CpuMap::new(cpus),
            multiple: CpuMap::new(cpus),
            count: AtomicUsize::new(0),
        }
    }
    pub fn len(&self) -> usize {
        self.count.load(Relaxed)
    }
    pub fn occupied(&self) -> CpuSet {
        self.occupied.load(Relaxed)
    }
    pub fn local_word(&self, slot: usize) -> u64 {
        self.occupied.local_word(slot)
    }
    pub fn local(&self, slot: usize) -> bool {
        self.occupied.contains(slot, Relaxed)
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    pub fn change(&self, slot: usize, before: usize, after: usize) {
        if before == after {
            return;
        }
        self.count.fetch_add(after.wrapping_sub(before), Relaxed);
        if before == 0 {
            self.occupied.insert(slot, Relaxed);
        } else if after == 0 {
            self.occupied.remove(slot, Relaxed);
        }
        if before < 2 && after >= 2 {
            self.multiple.insert(slot, Relaxed);
        } else if before >= 2 && after < 2 {
            self.multiple.remove(slot, Relaxed);
        }
    }
    pub fn targets(&self) -> impl ExactSizeIterator<Item = (CpuSet, usize)> {
        self.occupied()
            .into_iter()
            .map(|cpu| (CpuSet::one(cpu), cpu))
    }
    pub fn destination(
        &self,
        affinity: &CpuSet,
        previous: usize,
        active: &CpuSet,
        running: &CpuSet,
    ) -> usize {
        let possible = affinity.intersection(&active.union(running));
        if possible.is_empty() {
            // Before the first CPU enters, affinity describes eligibility,
            // not available parallelism. Keep each cohort in FIFO order.
            return if affinity.contains(previous) {
                previous
            } else {
                affinity.first().unwrap_or(previous)
            };
        }
        let free = possible.without(&self.occupied());
        let choices = if !free.is_empty() {
            let idle = free.without(running);
            if idle.is_empty() {
                free
            } else {
                idle
            }
        } else {
            let spread = possible.without(&self.multiple.load(Relaxed));
            if spread.is_empty() {
                possible
            } else {
                spread
            }
        };
        if choices.contains(previous) {
            previous
        } else {
            choices.first().unwrap()
        }
    }
    pub fn donors(&self, active: &CpuSet, running: &CpuSet) -> CpuSet {
        let occupied = self.occupied();
        self.multiple
            .load(Relaxed)
            .union(&occupied.without(&active.without(running)))
    }
}

/// Only cold worker activation needs to examine the affinities of all jobs.
pub struct Expansion {
    desired: usize,
    active: CpuSet,
    valid: CpuSet,
    selected: CpuSet,
    eligible: CpuSet,
}
impl Expansion {
    pub fn new(active: CpuSet, cpus: usize, demand: usize) -> Self {
        let valid = CpuSet::possible(cpus);
        Self {
            selected: active.intersection(&valid),
            active,
            valid,
            desired: demand.min(cpus),
            eligible: CpuSet::default(),
        }
    }
    pub fn consider(&mut self, mask: CpuSet) {
        let choices = mask.intersection(&self.valid);
        self.eligible = self.eligible.union(&choices);
        if !choices.intersects(&self.selected) {
            if let Some(cpu) = choices.first() {
                self.selected.insert(cpu);
            }
        }
    }
    pub fn additional(mut self) -> CpuSet {
        let missing = self.desired.saturating_sub(self.selected.count());
        for cpu in self
            .eligible
            .without(&self.selected)
            .into_iter()
            .take(missing)
        {
            self.selected.insert(cpu);
        }
        self.selected.without(&self.active)
    }
}

/// Existing fair ready-queue handoff interval. This is a cooperative quantum,
/// not a host real-time deadline; the syscall and executor share its value.
pub const FAIR_QUANTUM_NS: u64 = 250_000;

/// Protect only a new owner after a contested handoff. Never extend a
/// continuous run on kernel reentry or defer an earlier execution deadline.
#[inline]
pub fn handoff_deadline(
    yielded: Option<u32>,
    next: u32,
    began: trames_shared::time::Instant,
) -> Option<trames_shared::time::Instant> {
    if yielded? == next {
        return None;
    }
    Some(began + core::time::Duration::from_micros(25))
}

/// Assign in queue order, preferring the lowest free eligible slot.
/// Displacement state is indexed by CPU number, independently of task IDs.
pub fn assign_cpus<M: Into<CpuSet>>(
    ready: impl IntoIterator<Item = (u32, M)>,
    count: usize,
) -> Vec<(u32, usize)> {
    let mut output = Vec::<(u32, usize)>::with_capacity(count);
    if count == 0 {
        return output;
    }
    let mut free = CpuSet::possible(count);
    let mut masks = Vec::<CpuSet>::with_capacity(count);
    let mut owner = alloc::vec![0usize; count];
    let mut parent = alloc::vec![None; count];
    for (pid, mask) in ready {
        let root = mask.into();
        let mut from: Option<usize> = None;
        let mut visited = CpuSet::default();
        loop {
            let eligible = from.map_or(&root, |slot| &masks[owner[slot]]);
            if let Some(mut slot) = eligible.into_iter().find(|&cpu| free.contains(cpu)) {
                free.remove(slot);
                while let Some(prev) = from {
                    let rank = owner[prev];
                    owner[slot] = rank;
                    output[rank].1 = slot;
                    slot = prev;
                    from = parent[prev];
                }
                owner[slot] = output.len();
                masks.push(root);
                output.push((pid, slot));
                break;
            }
            if let Some(next) = eligible
                .into_iter()
                .find(|&cpu| cpu < count && !visited.contains(cpu))
            {
                visited.insert(next);
                parent[next] = from;
                from = Some(next);
            } else if let Some(prev) = from {
                from = parent[prev];
            } else {
                break;
            }
        }
        if free.is_empty() {
            break;
        }
    }
    output
}

/// A CPU owns the first dispatch of at most its queue head. Removing that
/// head releases the preference. An affinity change revokes it immediately.
#[derive(Default)]
pub struct Claim(Option<usize>);
impl Claim {
    pub fn slot(&self, affinity: &CpuSet) -> Option<usize> {
        self.0.filter(|&slot| affinity.contains(slot))
    }
    pub fn assign(&mut self, slot: usize, affinity: &CpuSet) -> bool {
        if !affinity.contains(slot) || self.0.is_some() {
            return false;
        }
        self.0 = Some(slot);
        true
    }
    pub fn returning(
        &mut self,
        slot: usize,
        affinity: &CpuSet,
        sleeping: &CpuSet,
        ready: usize,
    ) -> bool {
        ready < sleeping.count() && sleeping.contains(slot) && self.assign(slot, affinity)
    }
    pub fn release(&mut self) {
        self.0 = None;
    }
}

/// Greedy coverage for wake selection and cooperative preemption hints.
/// Busy and free masks are disjoint. A slot can cover one ready actor.
/// This does not change a job's placement or reserve a CPU for it.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Coverage {
    pub assigned: CpuSet,
    pub contended: CpuSet,
    pub unmatched: bool,
}

/// The iterator is lazy: after all free and busy bits are accounted for,
/// its remaining length suffices even if later jobs have restricted affinity.
pub fn cover<M: Into<CpuSet>>(
    mut ready: impl ExactSizeIterator<Item = (M, usize)>,
    free: impl Into<CpuSet>,
    busy: impl Into<CpuSet>,
) -> Coverage {
    let mut free = free.into();
    let busy = busy.into();
    let mut result = Coverage::default();
    while !free.is_empty() || result.contended != busy {
        let Some((mask, previous)) = ready.next() else {
            return result;
        };
        let mask = mask.into();
        let slot = if mask.contains(previous) && free.contains(previous) {
            previous
        } else if let Some(slot) = mask.intersection(&free).first() {
            slot
        } else {
            result.unmatched = true;
            result.contended = result.contended.union(&mask.intersection(&busy));
            continue;
        };
        result.assigned.insert(slot);
        free.remove(slot);
    }
    result.unmatched |= ready.len() != 0;
    result
}

/// Reserved jobs have first claim. Otherwise the first eligible job decides
/// whether the queue uses FIFO or weighted service. Ties retain queue order.
/// Pass no reservation lookup when no jobs are reserved.
pub fn select<T: Copy>(
    ready: impl Iterator<Item = T> + Clone,
    slot: usize,
    floor: u64,
    reserved: Option<impl Fn(T) -> Option<usize>>,
    affinity: impl Fn(T) -> CpuSet,
    service: impl Fn(T) -> Option<u64>,
) -> Option<usize> {
    if let Some(reservation) = &reserved {
        if let Some(index) = ready.clone().position(|job| reservation(job) == Some(slot)) {
            return Some(index);
        }
    }
    let mut best = None;
    for (index, job) in ready.enumerate() {
        if reserved.as_ref().is_some_and(|r| r(job).is_some()) || !affinity(job).contains(slot) {
            continue;
        }
        let Some(value) = service(job) else {
            if best.is_none() {
                return Some(index);
            }
            continue;
        };
        // No later job can beat the first one at or below the service floor.
        if value <= floor {
            return Some(index);
        }
        if best.is_none_or(|(_, previous)| value < previous) {
            best = Some((index, value));
        }
    }
    best.map(|(index, _)| index)
}
#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    #[test]
    fn only_a_different_owner_after_yield_gets_a_bounded_window() {
        use trames_shared::time::Instant;
        let start = Instant::now();
        assert_eq!(handoff_deadline(None, 2, start), None);
        assert_eq!(handoff_deadline(Some(2), 2, start), None);
        let until = handoff_deadline(Some(1), 2, start).unwrap();
        assert_eq!(
            until.duration_since(start),
            core::time::Duration::from_micros(25)
        );
        assert!(until.duration_since(start).as_nanos() < FAIR_QUANTUM_NS.into());
        assert_eq!(handoff_deadline(Some(2), 2, until), None);
    }

    fn additional(
        active: u64,
        cpus: usize,
        running: usize,
        ready: impl ExactSizeIterator<Item = u64>,
    ) -> CpuSet {
        let mut expansion = Expansion::new(active.into(), cpus, running + ready.len());
        for mask in ready {
            expansion.consider(mask.into());
        }
        expansion.additional()
    }

    #[test]
    fn pinned_displacement_and_wake_span_machine_words() {
        let peers = (0..256).map(|cpu| (cpu as u32, CpuSet::one(cpu).union(&CpuSet::one(cpu + 1))));
        let assignment = assign_cpus(peers.chain([(256, CpuSet::one(0))]), 257);
        assert_eq!(assignment.len(), 257);
        assert!(assignment
            .iter()
            .all(|&(id, cpu)| cpu == (id as usize + 1) % 257));
        let queue = Runnable::new(257);
        queue.change(256, 0, 2);
        queue.change(65, 0, 1);
        let all = CpuSet::possible(257);
        let idle = CpuSet::default();
        assert_eq!(queue.destination(&all, 256, &all, &idle), 0);
        assert_eq!(queue.donors(&all, &idle), CpuSet::one(256));
        let coverage = cover(queue.targets(), all, idle);
        assert_eq!(coverage.assigned, CpuSet::one(65).union(&CpuSet::one(256)));
    }

    #[test]
    fn claims_require_idle_capacity_and_live_affinity() {
        let mut head = Claim::default();
        assert!(!head.returning(1, &3.into(), &2.into(), 1));
        assert!(!head.returning(1, &3.into(), &1.into(), 0));
        assert!(head.returning(1, &3.into(), &2.into(), 0));
        assert!(!head.assign(1, &2.into()));
        assert_eq!(head.slot(&3.into()), Some(1));
        assert_eq!(head.slot(&1.into()), None);
        head.release();
        assert!(head.assign(1, &2.into()));
        head.release();
        assert_eq!(head.slot(&3.into()), None);
    }

    #[test]
    fn capacity_covers_pinned_peers_before_filling_and_reads_each_mask_once() {
        let mut reads = 0;
        let ready = [15, 8, 4].into_iter().inspect(|_| reads += 1);
        assert_eq!(additional(1, 4, 0, ready), 12);
        assert_eq!(reads, 3);
        assert_eq!(additional(1, 4, 1, [15, 8, 4].into_iter()), 14);
        assert_eq!(additional(1, 4, 1, [16, 1].into_iter()), 0);
        assert_eq!(additional(0, 64, 0, [1 << 63].into_iter()), 1 << 63);
        assert_eq!(additional(0, 0, 0, [1].into_iter()), 0);
    }

    #[test]
    fn failed_branches_preserve_owners_and_try_the_next_slot() {
        // 3 must bypass pinned 1 and move 2. Then 4 cannot fit anywhere.
        let jobs = [(1, 1), (2, 6), (3, 3), (4, 3), (5, 8), (6, 15)];
        let chosen = assign_cpus(jobs.into_iter().inspect(|&(pid, _)| assert!(pid < 6)), 4);
        assert_eq!(chosen, [(1, 0), (2, 2), (3, 1), (5, 3)]);
        assert_eq!(assign_cpus([(7, 8), (8, u64::MAX)], 1), [(8, 0)]);
        assert_eq!(assign_cpus([(9, 1 << 63)], 64), [(9, 63)]);
    }

    #[test]
    fn full_displacement_chain_reaches_last_slot_in_queue_order() {
        let jobs = (0..31).map(|i| (i + 1, 3u64 << i)).chain([(32, 1)]);
        let chosen = assign_cpus(jobs, 32);
        assert_eq!(chosen.len(), 32);
        for (i, &pair) in chosen.iter().enumerate() {
            assert_eq!(pair, (i as u32 + 1, (i + 1) % 32));
        }
    }

    #[test]
    fn keep_priority_when_a_pinned_task_displaces_a_flexible_one() {
        assert_eq!(assign_cpus([(1, 3), (2, 1), (3, 2)], 2), [(1, 1), (2, 0)]);
        assert!(assign_cpus([(1, 3)], 0).is_empty());
    }

    #[test]
    fn coverage_matches_full_walk_including_pinned_and_unavailable_slots() {
        // Three CPUs, all disjoint idle/busy sets, three jobs with arbitrary
        // masks and the same or different previous workers.
        for free in 0..8u64 {
            for busy in 0..8u64 {
                if free & busy != 0 {
                    continue;
                }
                for masks in 0..512u64 {
                    for previous in [[0, 0, 0], [2, 1, 0], [0, 1, 2]] {
                        let jobs: [(u64, usize); 3] =
                            core::array::from_fn(|i| ((masks >> (3 * i)) & 7, previous[i]));
                        for n in 0..=3 {
                            let mut assigned = 0u64;
                            let mut expected = Coverage::default();
                            for &(mask, worker) in &jobs[..n] {
                                let eligible = mask & free & !assigned;
                                if eligible == 0 {
                                    expected.unmatched = true;
                                    expected.contended =
                                        expected.contended.union(&(mask & busy).into());
                                } else if eligible & (1 << worker) != 0 {
                                    assigned |= 1 << worker;
                                } else {
                                    assigned |= 1 << eligible.trailing_zeros();
                                }
                            }
                            expected.assigned = assigned.into();
                            assert_eq!(cover(jobs[..n].iter().copied(), free, busy), expected);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn bounded_reads_for_a_saturated_queue_but_late_pinned_work_still_counts() {
        for (free, busy, reads) in [(0, 0, 0), (15, 0, 4), (0, 15, 1), (3, 12, 3)] {
            let mut visited = 0;
            let plan = cover(
                (0..4096usize).map(|_| {
                    visited += 1;
                    (15, 0)
                }),
                free,
                busy,
            );
            assert_eq!(visited, reads);
            assert_eq!(
                plan,
                Coverage {
                    assigned: free.into(),
                    contended: busy.into(),
                    unmatched: true
                }
            );
        }
        let mut jobs = vec![(1, 0); 4096];
        jobs.push((2, 1));
        assert_eq!(cover(jobs.into_iter(), 0, 3).contended, 3);
    }

    #[test]
    fn reservation_fifo_and_weighted_service_preserve_queue_order() {
        let pick = |reserved: [Option<usize>; 4], masks: [u64; 4], service: [Option<u64>; 4]| {
            select(
                0..4usize,
                0,
                10,
                Some(|i: usize| reserved[i]),
                |i| masks[i].into(),
                |i| service[i],
            )
        };
        let weighted = [Some(22), None, Some(12), Some(12)];
        assert_eq!(pick([None; 4], [1; 4], weighted), Some(2));
        assert_eq!(pick([None; 4], [2, 1, 1, 1], weighted), Some(1));
        assert_eq!(pick([None; 4], [2; 4], weighted), None);
        assert_eq!(pick([None, None, Some(1), None], [1; 4], weighted), Some(3));
        assert_eq!(pick([None, None, None, Some(0)], [1; 4], weighted), Some(3));
    }

    #[test]
    fn no_reservations_and_a_floor_winner_skip_the_tail() {
        let ready = (0..4096).inspect(|i| assert!(*i < 2));
        let winner = select(
            ready,
            0,
            10,
            None::<fn(i32) -> Option<usize>>,
            |_| 1.into(),
            |i| Some(if i == 0 { 20 } else { 5 }),
        );
        assert_eq!(winner, Some(1));
    }
}
