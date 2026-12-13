// SPDX-License-Identifier: GPL-3.0-or-later
//! Ready queue policy shared by hosted workers and the freestanding kernel.
use alloc::{vec, vec::Vec};

/// Existing fair ready-queue handoff interval. This is a cooperative quantum,
/// not a host real-time deadline; the syscall and executor share its value.
pub const FAIR_QUANTUM_NS: u64 = 250_000;

/// Preserve round-robin queue priority while relocating an earlier flexible
/// task when a later pinned task needs its slot. Mask width is at most 32 CPUs.
pub fn assign_cpus(ready: impl IntoIterator<Item = (u32, u64)>, count: usize) -> Vec<(u32, usize)> {
    fn place(pid: u32, mask: u64, slots: &mut [Option<(u32, u64)>], visited: &mut u64) -> bool {
        let eligible = mask & !*visited;
        // Equal/full masks take the same lowest-free-slot fast path as before.
        if let Some(slot) = slots
            .iter()
            .enumerate()
            .find_map(|(i, p)| (eligible & (1 << i) != 0 && p.is_none()).then_some(i))
        {
            slots[slot] = Some((pid, mask));
            return true;
        }
        for slot in 0..slots.len() {
            if eligible & (1 << slot) == 0 {
                continue;
            }
            *visited |= 1 << slot;
            let (previous, previous_mask) = slots[slot].expect("occupied eligible slot");
            if place(previous, previous_mask, slots, visited) {
                slots[slot] = Some((pid, mask));
                return true;
            }
        }
        false
    }
    let mut slots = vec![None; count];
    let mut selected = Vec::new();
    for (pid, mask) in ready {
        if place(pid, mask, &mut slots, &mut 0) {
            selected.push(pid);
            if selected.len() == count {
                break;
            }
        }
    }
    selected
        .into_iter()
        .map(|pid| {
            let slot = slots
                .iter()
                .position(|p| p.is_some_and(|p| p.0 == pid))
                .expect("assigned task");
            (pid, slot)
        })
        .collect()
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
