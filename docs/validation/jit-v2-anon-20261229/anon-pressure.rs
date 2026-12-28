// SPDX-License-Identifier: GPL-3.0-or-later
//! Standalone validation example for a staged trames-jit-v2 checkout.
#![recursion_limit = "512"]
use std::{sync::Barrier, time::Instant};
use trames_engine::{Cpu as Backend, SliceOutcome};
use trames_execution::Registers;
use trames_jit_v2::{Cpu, Engine};
use trames_memory::{Memory, Permissions, PAGE_SIZE as P};

const PC: u64 = 0x10000;
const DATA: u64 = 1 << 24;
const SIZE: u64 = 48 << 20;

fn branch(i: isize) -> u32 {
    0x54000001 | ((i as u32 & 0x7ffff) << 5)
}

fn program(name: &str, width: u32, verify: bool) -> Vec<u32> {
    let mut code = Vec::new();
    let mut checks = Vec::new();
    let paired = name.starts_with("stp");
    for page in 0..(if paired && verify { 2 } else { width }) {
        let offset = if paired { page << 10 } else { page << 19 };
        if verify {
            code.push(0xf9400004 | offset); // ldr x4,[x0,#4096*page]
            code.push(0xeb01009f); // cmp x4,x1
            checks.push(code.len());
            code.push(0);
        } else if paired {
            if name == "stp-mixed" {
                code.push(0xf9000001);
            }
            code.push(0xa9000401); // stp x1,x1,[x0]
        } else {
            code.push(0xf9000001 | offset); // str x1,[x0,#4096*page]
        }
    }
    code.push(0x8b020000); // add x0,x0,x2
    code.push(0xf1000463); // subs x3,x3,#1
    code.push(branch(-(code.len() as isize)));
    for i in checks {
        code[i] = branch((code.len() - i) as isize);
    }
    code.push(0xd4000001);
    code
}

fn sample(name: &str, threads: usize, stride: i64, width: u32, split: bool, trial: usize) {
    let mut m = Memory::new(4usize << 30);
    m.map(PC, 4 * P, Permissions::RW).unwrap();
    m.map(DATA, SIZE, Permissions::RW).unwrap();
    for (pc, verify) in [(PC, false), (PC + 256, true)] {
        for (i, word) in program(name, width, verify).into_iter().enumerate() {
            m.write_array(pc + i as u64 * 4, word.to_le_bytes())
                .unwrap();
        }
    }
    m.protect(PC, 4 * P, Permissions::RX).unwrap();
    let mut registry = Cpu::memory_context();
    Cpu::initialize_mm(&mut m).unwrap();
    let views: Vec<_> = (0..threads)
        .map(|_| {
            let mut view = m.parallel_view(&mut registry).unwrap();
            Cpu::bind_access(&mut view);
            view
        })
        .collect();
    let barrier = Barrier::new(threads);
    let span = SIZE / threads as u64;
    let count = span / stride.unsigned_abs() - u64::from(split);
    let runs = std::thread::scope(|scope| {
        let workers: Vec<_> = views
            .into_iter()
            .enumerate()
            .map(|(i, mut view)| {
                let barrier = &barrier;
                scope.spawn(move || {
                    let mut engine = Engine::default();
                    engine.set_statistics(true);
                    let base = DATA
                        + i as u64 * span
                        + if name.starts_with("stp") {
                            P - 8
                        } else if split {
                            P - 4
                        } else if stride < 0 {
                            span - P
                        } else {
                            0
                        };
                    let mut cpu = Cpu::new(PC, DATA);
                    let mut passes = Vec::new();
                    for pc in [PC, PC + 256] {
                        cpu.set_pc(pc);
                        cpu.set_x(0, base);
                        cpu.set_x(1, 0xbabe_0000_0000_0000 + i as u64 + 1);
                        cpu.set_x(2, stride as u64);
                        cpu.set_x(3, count);
                        barrier.wait();
                        let start = Instant::now();
                        loop {
                            let result = cpu.run_cooperative(&mut engine, &mut view, u64::MAX);
                            match result {
                                SliceOutcome::Syscall { .. } => break,
                                SliceOutcome::Yield { .. } => continue,
                                r => panic!("{r:?}"),
                            }
                        }
                        let ns = start.elapsed().as_nanos();
                        assert_eq!(cpu.x(3), 0, "verification failed at {:#x}", cpu.x(0));
                        assert_eq!(
                            cpu.x(0),
                            base.wrapping_add((stride as u64).wrapping_mul(count))
                        );
                        passes.push((ns, engine.stats));
                    }
                    (passes, engine)
                })
            })
            .collect();
        workers
            .into_iter()
            .map(|t| t.join().unwrap())
            .collect::<Vec<_>>()
    });
    m.publish_joined().unwrap();
    let charged = m.resident_bytes() / P as usize;
    let maps = std::fs::read_to_string("/proc/self/maps")
        .unwrap()
        .lines()
        .count();
    let faults: u64 = runs.iter().map(|r| r.0[0].1.fastmem_faults).sum();
    let projections: u64 = runs.iter().map(|r| r.0[0].1.fastmem_projections).sum();
    let failures: u64 = runs
        .iter()
        .map(|r| r.0[0].1.fastmem_projection_failures)
        .sum();
    let fallback: u64 = runs.iter().map(|r| r.0[0].1.fallback_instructions).sum();
    let write_ns = runs.iter().map(|r| r.0[0].0).max().unwrap();
    let read_ns = runs.iter().map(|r| r.0[1].0).max().unwrap();
    let start = Instant::now();
    m.unmap(DATA, SIZE).unwrap();
    assert!(m.resident_bytes() <= 4 * P as usize);
    drop(m);
    drop(registry);
    drop(runs);
    let cleanup = start.elapsed().as_nanos();
    println!("{name},{threads},{trial},{write_ns},{read_ns},{cleanup},{faults},{projections},{failures},{fallback},{charged},{maps}");
}

fn main() {
    assert!(trames_jit_v2::NATIVE_COMPILED);
    let n = std::env::args()
        .nth(1)
        .map(|s| s.parse().unwrap())
        .unwrap_or(7);
    println!("case,threads,trial,write_ns,read_ns,cleanup_ns,faults,projections,failures,fallback,charged_pages,vmas");
    for t in 0..n {
        for workers in [1, 6] {
            for (name, step, width, split) in [
                ("sequential", 4096, 1, false),
                ("reverse", -4096, 1, false),
                ("triples", 131072, 3, false),
                ("stp", 4096, 1, true),
                ("stp-mixed", 4096, 1, true),
            ] {
                sample(name, workers, step, width, split, t);
            }
        }
    }
}
