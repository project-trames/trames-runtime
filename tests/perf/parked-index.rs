// SPDX-License-Identifier: GPL-3.0-or-later
//! Compare heap requests for scheduler indexes with the six trees in 9761c234.
//! Also compare rebuilding a parked queue on pause with selective transfer.
//! Reuse preallocated synthetic jobs. Exclude jobs, allocator overhead and RSS.
//! rustc --edition=2021 -O tests/perf/parked-index.rs -o target/parked-index
extern crate alloc;
#[allow(dead_code)]
#[path = "../../crates/trames-kernel/src/parked.rs"]
mod parked;
use parked::{Interest, Parked, Wait};
use std::{
    alloc::{GlobalAlloc, Layout, System},
    collections::{BTreeMap, BTreeSet},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed},
        Arc,
    },
    time::Instant,
};
static COUNT: AtomicUsize = AtomicUsize::new(0);
static SIZE: AtomicUsize = AtomicUsize::new(0);
struct Meter;
// SAFETY: forward each allocation and deallocation with its original layout.
// Relaxed counters neither allocate nor access the payload. Only successful
// runs of this single-threaded benchmark report samples.
unsafe impl GlobalAlloc for Meter {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        COUNT.fetch_add(1, Relaxed);
        SIZE.fetch_add(l.size(), Relaxed);
        unsafe { System.alloc(l) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        SIZE.fetch_sub(l.size(), Relaxed);
        unsafe { System.dealloc(p, l) }
    }
}
#[global_allocator]
static GLOBAL: Meter = Meter;
struct Job {
    id: u32,
    domain: Arc<AtomicBool>,
    deadline: Option<Instant>,
    current: Interest,
    registered: Interest,
}
impl Wait for Box<Job> {
    type Time = Instant;
    fn registration(&mut self) -> &mut Interest {
        &mut self.registered
    }
    fn interest(&self) -> Interest {
        self.current
    }
    fn deadline(&self) -> Option<Instant> {
        self.deadline
    }
}
fn main() {
    println!("profile baseline_bytes current_bytes baseline_allocations current_allocations");
    for (profile, flags) in [
        ("none", 0),
        ("timer", 1),
        ("external", 2),
        ("timed-external", 3),
        ("all", 15),
    ] {
        let mut jobs = BTreeMap::new();
        let mut time = BTreeSet::new();
        let mut index = BTreeMap::new();
        let mut ext = BTreeSet::new();
        let mut gpu = BTreeSet::new();
        let mut compile = BTreeSet::new();
        let mut queue = Parked::default();
        let domain = Arc::new(AtomicBool::new(false));
        let mut data: Vec<_> = (0..4096u32)
            .map(|id| {
                (
                    id,
                    Box::new(Job {
                        id,
                        domain: domain.clone(),
                        deadline: (flags & 1 != 0).then(Instant::now),
                        current: Interest {
                            external: flags & 2 != 0,
                            device: flags & 4 != 0,
                            compiling: flags & 8 != 0,
                        },
                        registered: Interest::default(),
                    }),
                )
            })
            .collect();
        let baseline = SIZE.load(Relaxed);
        let count = COUNT.load(Relaxed);
        for (id, j) in data.drain(..) {
            if let Some(d) = j.deadline() {
                time.insert((d, id));
                index.insert(id, d);
            }
            if j.current.external {
                ext.insert(id);
            }
            if j.current.device {
                gpu.insert(id);
            }
            if j.current.compiling {
                compile.insert(id);
            }
            jobs.insert(id, j);
        }
        let bytes = SIZE.load(Relaxed) - baseline;
        let allocations = COUNT.load(Relaxed) - count;
        data.extend(jobs);
        drop((time, index, ext, gpu, compile));
        assert_eq!(SIZE.load(Relaxed), baseline);
        let count = COUNT.load(Relaxed);
        for (id, j) in data.drain(..) {
            queue.register(id);
            assert!(queue.insert(id, j).is_none());
        }
        let bytes2 = SIZE.load(Relaxed) - baseline;
        let allocations2 = COUNT.load(Relaxed) - count;
        assert_eq!(queue.len(), 4096);
        println!("{profile} {bytes} {bytes2} {allocations} {allocations2}");
        for id in 0..4096 {
            data.push((id, queue.remove(&id).unwrap()));
        }
        assert!(!queue.external() && !queue.device_pending() && queue.compile_count() == 0);
        assert_eq!(queue.next_deadline(), None);
        drop(queue);
        assert_eq!(SIZE.load(Relaxed), baseline);
    }

    capture::<false>();
    capture::<true>();
}

// Compare identical arithmetic predicates first. Then include a model of
// task -> domain -> flag versus the registered handle held by each job.
// Both exclude the common handoff to the paused domain and its notification.
fn capture<const LOOKUP: bool>() {
    println!("lookup={LOOKUP}");
    println!("paused old_alloc new_alloc old_ns new_ns");
    for paused in [0, 1, 32, 2048, 4000, 4096] {
        let mut allocs = [0; 2];
        let mut times = [vec![], vec![]];
        for turn in 0..16 {
            for mode in [turn % 2, 1 - turn % 2] {
                let mut queue = Parked::default();
                let mut held = Vec::with_capacity(paused);
                let now = Instant::now();
                let mut tasks = BTreeMap::new();
                let mut domains = BTreeMap::new();
                for id in 0..4096u32 {
                    let selected = (id as usize * 17) % 4096 < paused;
                    let key = u64::from(selected);
                    tasks.insert(id, key);
                    let domain = domains
                        .entry(key)
                        .or_insert_with(|| Arc::new(AtomicBool::new(selected)))
                        .clone();
                    queue.register(id);
                    queue.insert(
                        id,
                        Box::new(Job {
                            id,
                            domain,
                            deadline: Some(now),
                            current: Interest {
                                external: true,
                                ..Default::default()
                            },
                            registered: Interest::default(),
                        }),
                    );
                }
                let selected = |job: &Box<Job>| (job.id as usize * 17) % 4096 < paused;
                let count = COUNT.load(Relaxed);
                let start = Instant::now();
                let all = || {
                    if LOOKUP {
                        domains.values().all(|d| d.load(Relaxed))
                    } else {
                        paused == 4096
                    }
                };
                if mode == 0 {
                    for (id, job) in std::mem::take(&mut queue) {
                        let take = if LOOKUP {
                            domains[&tasks[&id]].load(Relaxed)
                        } else {
                            selected(&job)
                        };
                        if take {
                            held.push(job);
                        } else {
                            queue.register(id);
                            queue.insert(id, job);
                        }
                    }
                } else if all() {
                    for job in std::mem::take(&mut queue).into_values() {
                        held.push(job);
                    }
                } else {
                    queue.transfer_if(
                        |j| {
                            if LOOKUP {
                                j.domain.load(Relaxed)
                            } else {
                                selected(j)
                            }
                        },
                        |job| held.push(job),
                    );
                }
                let ns = start.elapsed().as_nanos();
                allocs[mode] = COUNT.load(Relaxed) - count;
                assert_eq!(held.len(), paused);
                assert!(held.iter().all(selected));
                assert_eq!(queue.len(), 4096 - paused);
                assert_eq!(queue.external(), paused != 4096);
                assert_eq!(queue.expired(now).len(), 4096 - paused);
                if turn != 0 {
                    times[mode].push(ns);
                }
            }
        }
        for v in &mut times {
            v.sort_unstable();
        }
        println!(
            "{paused} {} {} {} {}",
            allocs[0], allocs[1], times[0][7], times[1][7]
        );
    }
}
