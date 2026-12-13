// SPDX-License-Identifier: GPL-3.0-or-later
//! Isolate recipient lookup in a mapping checkpoint. The two loops mirror
//! process_lifecycle.rs at 7ad83b68 and Checkpoint::install_views. Integers
//! stand in for views. No mapping, VM exit, locking or scheduling is timed.
//! rustc -O --edition=2021 tests/perf/checkpoint-views.rs -o /tmp/checkpoint-views

use std::{cell::Cell, hint::black_box, sync::Arc, time::Instant};
struct Job {
    work: Work,
    stats: Stats,
}
struct Work {
    pid: u32,
    memory: Option<usize>,
}
struct Stats {
    worker: usize,
}
struct Paused {
    pid: u32,
    slot: usize,
    next: Cell<usize>,
}
impl Paused {
    fn prepare(&self, n: usize) {
        self.next.set(n);
    }
}
struct Set {
    jobs: Vec<Box<Job>>,
    peers: Vec<Arc<Paused>>,
}
type Input = Vec<(u32, usize, usize)>;
#[inline(never)]
fn lookup_by_pid(checkpoint: &mut Set, views: Input) {
    for (pid, _, view) in views {
        if let Some(peer) = checkpoint.peers.iter().find(|peer| peer.pid == pid) {
            peer.prepare(view);
            continue;
        }
        checkpoint
            .jobs
            .iter_mut()
            .find(|j| j.work.pid == pid)
            .expect("captured original CPU")
            .work
            .memory = Some(view);
    }
}
#[inline(never)]
fn in_order(checkpoint: &mut Set, views: Input) {
    assert_eq!(views.len(), checkpoint.jobs.len() + checkpoint.peers.len());
    let mut views = views.into_iter();
    for job in &mut checkpoint.jobs {
        let (pid, slot, view) = views.next().unwrap();
        assert_eq!((pid, slot), (job.work.pid, job.stats.worker));
        job.work.memory = Some(view);
    }
    for peer in &checkpoint.peers {
        let (pid, slot, view) = views.next().unwrap();
        assert_eq!((pid, slot), (peer.pid, peer.slot));
        peer.prepare(view);
    }
}
fn main() {
    println!("actors parked lookup_ns ordered_ns");
    for n in [1usize, 4, 16, 64, 256, 1024] {
        let k = (n / 4).min(4);
        let mut s = Set {
            jobs: (0..n - k)
                .map(|i| {
                    Box::new(Job {
                        work: Work {
                            pid: i as u32,
                            memory: None,
                        },
                        stats: Stats { worker: i % 4 },
                    })
                })
                .collect(),
            peers: (n - k..n)
                .map(|i| {
                    Arc::new(Paused {
                        pid: i as u32,
                        slot: i % 4,
                        next: Cell::new(0),
                    })
                })
                .collect(),
        };
        let input: Input = (0..n).map(|i| (i as u32, i % 4, i + 1)).collect();
        let mut times = [vec![], vec![]];
        for round in 0..16 {
            for which in [round % 2, 1 - round % 2] {
                let count = (65536 / n).max(64);
                let batch: Vec<_> = (0..count).map(|_| input.clone()).collect();
                let f = if which == 0 { lookup_by_pid } else { in_order };
                for job in &mut s.jobs {
                    job.work.memory = None;
                }
                for peer in &s.peers {
                    peer.next.set(0);
                }
                let start = Instant::now();
                for a in batch {
                    f(black_box(&mut s), black_box(a));
                }
                let ns = start.elapsed().as_nanos() as f64 / count as f64;
                for j in &s.jobs {
                    assert_eq!(j.work.memory, Some(j.work.pid as usize + 1));
                }
                for p in &s.peers {
                    assert_eq!(p.next.get(), p.pid as usize + 1);
                }
                if round >= 1 {
                    times[which].push(ns);
                }
            }
        }
        for v in &mut times {
            v.sort_by(f64::total_cmp);
        }
        println!("{n} {k} {:.1} {:.1}", times[0][7], times[1][7]);
    }
}
