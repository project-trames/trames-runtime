// SPDX-License-Identifier: GPL-3.0-or-later
extern crate std;
use super::*;

#[test]
fn wake_decision_matches_eager_checks() {
    for running in 0..4u64 {
        for sleeping in 0..4u64 {
            if running & sleeping != 0 {
                continue;
            }
            for flags in 0..256 {
                let stopped = flags & 1 != 0;
                let waiting = flags & 2 != 0;
                let completing = usize::from(flags & 4 != 0);
                let maintenance = flags & 8 != 0;
                let earlier_sleep = flags & 16 != 0;
                let earlier_event = flags & 32 != 0;
                let external = flags & 64 != 0;
                let idle_probe = flags & 128 != 0;
                let capacity = Capacity {
                    active: 3.into(),
                    running: running.into(),
                    sleeping: sleeping.into(),
                    completing,
                    waiting_for_events: waiting,
                };
                for ready in [&[][..], &[(1, 0)], &[(3, 1), (1, 0)], &[(2, 0), (2, 1)]] {
                    let plan = capacity.plan(
                        stopped,
                        ready.iter().map(|&(mask, cpu)| (CpuSet::from(mask), cpu)),
                        || Demand {
                            maintenance_due: maintenance,
                            earlier_sleep,
                            earlier_event,
                            external,
                            idle_probe,
                        },
                    );
                    let covered = cover(ready.iter().copied(), sleeping, 0);
                    let mut slots = if stopped {
                        sleeping.into()
                    } else {
                        covered.assigned
                    };
                    let awake = (3 & !running & !sleeping).count_ones() as usize
                        > completing + usize::from(waiting);
                    if !stopped
                        && slots == 0
                        && !awake
                        && sleeping != 0
                        && (maintenance || earlier_sleep || external && !waiting || idle_probe)
                    {
                        slots = CpuSet::one(sleeping.trailing_zeros() as usize);
                    }
                    let interrupt_wait = waiting
                        && (stopped
                            || covered.unmatched
                            || slots == 0 && !awake && (maintenance || earlier_event));
                    assert_eq!(
                        plan,
                        Plan {
                            slots,
                            interrupt_wait
                        }
                    );
                }
            }
        }
    }
}

#[test]
fn skip_unneeded_probes_and_avoid_relaying_a_wake() {
    let mut pool = Capacity {
        active: 3.into(),
        running: 0.into(),
        sleeping: 3.into(),
        completing: 0,
        waiting_for_events: false,
    };
    let skip = || panic!("no external or deadline query expected");
    assert_eq!(pool.plan(false, [(3.into(), 0)].into_iter(), skip).slots, 1);
    pool.sleeping = 2.into();
    assert_eq!(pool.plan(false, core::iter::empty(), skip), Plan::default());
    pool.completing = 1;
    let due = || Demand {
        maintenance_due: true,
        ..Default::default()
    };
    assert_eq!(pool.plan(false, core::iter::empty(), due).slots, 2);
    pool.sleeping = 0.into();
    assert_eq!(pool.plan(false, core::iter::empty(), skip), Plan::default());
    pool.waiting_for_events = true;
    assert!(pool.plan(false, core::iter::empty(), due).interrupt_wait);
    assert!(
        pool.plan(false, [(3.into(), 0)].into_iter(), skip)
            .interrupt_wait
    );
    assert!(pool.plan(true, core::iter::empty(), skip).interrupt_wait);
}

#[test]
fn native_and_cooperative_elections_have_one_winner_per_turn() {
    let owner = Maintenance::default();
    let start = std::sync::Barrier::new(8);
    for _ in 0..4 {
        assert_eq!(owner.owner(), None);
        std::thread::scope(|scope| {
            for slot in 0..8 {
                let start = &start;
                let owner = &owner;
                scope.spawn(move || {
                    start.wait();
                    let selected = owner.elect(slot);
                    assert_eq!(owner.owner(), Some(selected));
                    assert_eq!(owner.elect(slot), selected);
                });
            }
        });
        assert!(owner.owner().unwrap() < 8);
        owner.clear();
    }
}
