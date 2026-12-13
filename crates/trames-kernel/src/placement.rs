// SPDX-License-Identifier: GPL-3.0-or-later
//! Ready queue policy shared by hosted workers and the freestanding kernel.
use alloc::vec::Vec;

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
