// SPDX-License-Identifier: GPL-3.0-or-later
//! Ready queue policy shared by hosted workers and the freestanding kernel.
use alloc::vec::Vec;

/// The scheduling ABI currently expresses processor affinity in one machine
/// mask. This bounds addressable CPUs, never the number of runnable tasks.
pub const CPU_BITS: usize = u64::BITS as usize;
pub fn cpu_mask(count: usize) -> u64 {
    u64::MAX
        .checked_shr(CPU_BITS.saturating_sub(count) as u32)
        .unwrap_or(0)
}

#[derive(Clone, Copy)]
pub struct Slots(pub u64);
impl Iterator for Slots {
    type Item = usize;
    fn next(&mut self) -> Option<usize> {
        if self.0 == 0 {
            return None;
        }
        let slot = self.0.trailing_zeros() as usize;
        self.0 &= self.0 - 1;
        Some(slot)
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        let n = self.0.count_ones() as usize;
        (n, Some(n))
    }
}
impl ExactSizeIterator for Slots {}

/// Owned jobs live behind the individual CPU locks. Each CPU is the only
/// writer of its bit while holding that lock. These are scheduling hints,
/// not publication of a job or a substitute for locking its queue. A local
/// handoff has a running owner until both the wait and the new turn commit.
/// An idle/last-owner decision is made by the control path, after all such
/// owners return. That path cannot observe a transient empty scheduler.
#[derive(Default)]
pub struct Runnable {
    occupied: AtomicU64,
    multiple: AtomicU64,
    count: AtomicUsize,
}
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
impl Runnable {
    pub fn len(&self) -> usize {
        self.count.load(Relaxed)
    }
    pub fn occupied(&self) -> u64 {
        self.occupied.load(Relaxed)
    }
    pub fn multiple(&self) -> u64 {
        self.multiple.load(Relaxed)
    }
    pub fn is_empty(&self) -> bool {
        self.occupied() == 0
    }
    pub fn change(&self, slot: usize, before: usize, after: usize) {
        if before == after {
            return;
        }
        let bit = 1u64 << slot;
        self.count.fetch_add(after.wrapping_sub(before), Relaxed);
        if before == 0 {
            self.occupied.fetch_or(bit, Relaxed);
        } else if after == 0 {
            self.occupied.fetch_and(!bit, Relaxed);
        }
        if before < 2 && after >= 2 {
            self.multiple.fetch_or(bit, Relaxed);
        } else if before >= 2 && after < 2 {
            self.multiple.fetch_and(!bit, Relaxed);
        }
    }
    pub fn targets(&self) -> impl ExactSizeIterator<Item = (u64, usize)> {
        Slots(self.occupied()).map(|cpu| (1 << cpu, cpu))
    }
    pub fn destination(&self, affinity: u64, previous: usize, active: u64, running: u64) -> usize {
        let possible = affinity & (active | running);
        if possible == 0 {
            // Before the first CPU enters, affinity describes eligibility,
            // not available parallelism. Keep each cohort in FIFO order.
            return if affinity == 0 || affinity & (1 << previous) != 0 {
                previous
            } else {
                affinity.trailing_zeros() as usize
            };
        }
        let occupied = self.occupied();
        let idle = possible & !running & !occupied;
        let free_queue = possible & !occupied;
        let spread = possible & !self.multiple();
        let choices = if idle != 0 {
            idle
        } else if free_queue != 0 {
            free_queue
        } else if spread != 0 {
            spread
        } else {
            possible
        };
        if choices == 0 || choices & (1 << previous) != 0 {
            previous
        } else {
            choices.trailing_zeros() as usize
        }
    }
    pub fn donors(&self, active: u64, running: u64) -> u64 {
        self.multiple() | self.occupied() & (running | !active)
    }
}

/// Only cold worker activation needs to examine the affinities of all jobs.
pub struct Expansion {
    desired: usize,
    active: u64,
    valid: u64,
    selected: u64,
    eligible: u64,
}
impl Expansion {
    pub fn new(active: u64, cpus: usize, demand: usize) -> Self {
        let valid = cpu_mask(cpus);
        Self {
            active,
            valid,
            desired: demand.min(cpus),
            selected: active & valid,
            eligible: 0,
        }
    }
    pub fn consider(&mut self, mask: u64) {
        let choices = mask & self.valid;
        self.eligible |= choices;
        if choices & self.selected == 0 {
            self.selected |= choices.isolate_lowest_one();
        }
    }
    pub fn additional(self) -> u64 {
        let mut selected = self.selected;
        let mut available = self.eligible & !selected;
        while (selected.count_ones() as usize) < self.desired && available != 0 {
            selected |= available.isolate_lowest_one();
            available &= available - 1;
        }
        selected & !self.active
    }
}

/// Existing fair ready-queue handoff interval. This is a cooperative quantum,
/// not a host real-time deadline; the syscall and executor share its value.
pub const FAIR_QUANTUM_NS: u64 = 250_000;

/// Allocate the result for callers without their own placement buffer.
pub fn assign_cpus(ready: impl IntoIterator<Item = (u32, u64)>, count: usize) -> Vec<(u32, usize)> {
    assign_into(ready, count, &mut [(0, 0); 64]).to_vec()
}

/// Assign in queue order, preferring the lowest free eligible slot. Each job
/// occurs once. The caller provides space for `count` CPUs (at most 64).
pub fn assign_into<const N: usize>(
    ready: impl IntoIterator<Item = (u32, u64)>,
    count: usize,
    output: &mut [(u32, usize); N],
) -> &[(u32, usize)] {
    assert!(count <= N && N <= 64);
    if count == 0 {
        return &[];
    }
    const ROOT: u8 = u8::MAX;
    let active = u64::MAX >> (64 - count);
    let mut free = active;
    let mut selected = 0;
    let mut masks = [0u64; N]; // indexed by queue rank in output
    let mut owner = [0u8; N]; // slot -> rank
    let mut parent = [ROOT; N]; // slot -> preceding slot on the search path
    for (pid, mask) in ready {
        let root = mask & active;
        let mut from = ROOT;
        let mut visited = 0u64;
        loop {
            let eligible = if from == ROOT {
                root
            } else {
                masks[owner[from as usize] as usize]
            } & !visited;
            let available = eligible & free;
            if available != 0 {
                // Only change ownership once the entire displacement path fits.
                let mut slot = available.trailing_zeros() as usize;
                free &= !(1 << slot);
                while from != ROOT {
                    let prev = from as usize;
                    let rank = owner[prev];
                    owner[slot] = rank;
                    output[rank as usize].1 = slot;
                    slot = prev;
                    from = parent[prev];
                }
                owner[slot] = selected as u8;
                masks[selected] = root;
                output[selected] = (pid, slot);
                selected += 1;
                break;
            }
            if eligible != 0 {
                // Follow the lowest untried occupied slot. A failed subtree
                // stays visited when backing up to the next alternative.
                let next = eligible.trailing_zeros() as usize;
                visited |= 1 << next;
                parent[next] = from;
                from = next as u8;
            } else if from != ROOT {
                from = parent[from as usize];
            } else {
                break;
            }
        }
        if free == 0 {
            break;
        }
    }
    &output[..selected]
}

/// One first-dispatch preference per runnable job. Only ready jobs own a
/// claim. Leaving the queue, including for a checkpoint, releases the bit.
#[derive(Default)]
pub struct Claim(u64);

impl Claim {
    /// An affinity update may precede its queue notification.
    pub fn slot(&self, affinity: impl FnOnce() -> u64) -> Option<usize> {
        (self.0 != 0 && self.0 & affinity() != 0).then(|| self.0.trailing_zeros() as usize)
    }

    pub fn target(&self, affinity: u64) -> u64 {
        if self.0 & affinity != 0 {
            self.0
        } else {
            affinity
        }
    }
}

/// Queue-local reservation bits. Mutate together with the original job under
/// the queue's existing lock. No allocation or lookup by numeric task ID.
#[derive(Default)]
pub struct Reservations(u64);

impl Reservations {
    pub fn is_empty(&self) -> bool {
        self.0 == 0
    }

    pub fn assign(&mut self, claim: &mut Claim, slot: usize, affinity: u64) -> bool {
        let bit = 1u64 << slot;
        if bit & affinity == 0 || bit & self.0 != 0 || claim.0 != 0 {
            return false;
        }
        self.0 |= bit;
        claim.0 = bit;
        true
    }

    /// Prefer a returning task's cache only when there is idle capacity.
    pub fn returning(
        &mut self,
        claim: &mut Claim,
        slot: usize,
        affinity: u64,
        sleeping: u64,
        ready: usize,
    ) -> bool {
        ready < sleeping.count_ones() as usize && self.assign(claim, slot, affinity & sleeping)
    }

    pub fn release(&mut self, claim: &mut Claim) {
        self.0 &= !core::mem::take(&mut claim.0);
    }
}

/// New participants for an existing execution epoch. Pick one CPU for each
/// uncovered affinity first, then fill spare capacity in CPU order. Snapshot
/// each ready task once and return only bits that need activation.
pub fn additional(
    active: u64,
    cpus: usize,
    running: usize,
    ready: impl ExactSizeIterator<Item = u64>,
) -> u64 {
    let mut expansion = Expansion::new(active, cpus, running + ready.len());
    for mask in ready {
        expansion.consider(mask);
    }
    expansion.additional()
}

/// Greedy coverage for wake selection and cooperative preemption hints.
/// Busy and free masks are disjoint. A slot can cover one ready actor.
/// This does not change a job's placement or reserve a CPU for it.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Coverage {
    pub assigned: u64,
    pub contended: u64,
    pub unmatched: bool,
}

/// The iterator is lazy: after all free and busy bits are accounted for,
/// its remaining length suffices even if later jobs have restricted affinity.
pub fn cover(
    mut ready: impl ExactSizeIterator<Item = (u64, usize)>,
    mut free: u64,
    busy: u64,
) -> Coverage {
    let mut result = Coverage::default();
    while free != 0 || result.contended != busy {
        let Some((mask, previous)) = ready.next() else {
            return result;
        };
        let eligible = mask & free;
        if eligible == 0 {
            result.unmatched = true;
            result.contended |= mask & busy;
            continue;
        }
        let previous = 1u64 << previous;
        let slot = if eligible & previous != 0 {
            previous
        } else {
            eligible.isolate_lowest_one()
        };
        result.assigned |= slot;
        free &= !slot;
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
    affinity: impl Fn(T) -> u64,
    service: impl Fn(T) -> Option<u64>,
) -> Option<usize> {
    if let Some(reservation) = &reserved {
        if let Some(index) = ready.clone().position(|job| reservation(job) == Some(slot)) {
            return Some(index);
        }
    }
    let mut best = None;
    for (index, job) in ready.enumerate() {
        if reserved.as_ref().is_some_and(|r| r(job).is_some()) || affinity(job) & (1 << slot) == 0 {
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
    fn claims_require_idle_capacity_and_live_affinity() {
        let mut claims = Reservations::default();
        let mut a = Claim::default();
        let mut b = Claim::default();
        assert!(!claims.returning(&mut a, 1, 3, 2, 1));
        assert!(!claims.returning(&mut a, 1, 3, 1, 0));
        assert!(claims.returning(&mut a, 1, 3, 2, 0));
        assert!(!claims.assign(&mut b, 1, 2));
        assert_eq!(a.slot(|| 3), Some(1));
        assert_eq!(a.target(3), 2);
        assert_eq!(a.slot(|| 1), None);
        assert_eq!(a.target(1), 1);
        claims.release(&mut a);
        assert!(claims.assign(&mut b, 1, 2));
        claims.release(&mut a);
        assert!(!claims.is_empty());
        claims.release(&mut b);
        assert!(claims.is_empty());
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
        let mut out = [(0, 0); 4];
        // 3 must bypass pinned 1 and move 2. Then 4 cannot fit anywhere.
        let jobs = [(1, 1), (2, 6), (3, 3), (4, 3), (5, 8), (6, 15)];
        let chosen = assign_into(
            jobs.into_iter().inspect(|&(pid, _)| assert!(pid < 6)),
            4,
            &mut out,
        );
        assert_eq!(chosen, [(1, 0), (2, 2), (3, 1), (5, 3)]);
        assert_eq!(assign_into([(7, 8), (8, u64::MAX)], 1, &mut out), [(8, 0)]);
        assert_eq!(assign_cpus([(9, 1 << 63)], 64), [(9, 63)]);
    }

    #[test]
    fn full_displacement_chain_reaches_last_slot_in_queue_order() {
        let jobs = (0..31).map(|i| (i + 1, 3u64 << i)).chain([(32, 1)]);
        let mut out = [(0, 0); 32];
        let chosen = assign_into(jobs, 32, &mut out);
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
                            let mut expected = Coverage::default();
                            for &(mask, worker) in &jobs[..n] {
                                let eligible = mask & free & !expected.assigned;
                                if eligible == 0 {
                                    expected.unmatched = true;
                                    expected.contended |= mask & busy;
                                } else if eligible & (1 << worker) != 0 {
                                    expected.assigned |= 1 << worker;
                                } else {
                                    expected.assigned |= 1 << eligible.trailing_zeros();
                                }
                            }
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
                    assigned: free,
                    contended: busy,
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
                |i| masks[i],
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
            |_| 1,
            |i| Some(if i == 0 { 20 } else { 5 }),
        );
        assert_eq!(winner, Some(1));
    }
}
