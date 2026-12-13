// SPDX-License-Identifier: GPL-3.0-or-later
//! Compare heap requests for scheduler indexes with the six trees in 9761c234.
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
    sync::atomic::{AtomicUsize, Ordering::Relaxed},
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
        let mut data: Vec<_> = (0..4096u32)
            .map(|id| {
                (
                    id,
                    Box::new(Job {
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
}
