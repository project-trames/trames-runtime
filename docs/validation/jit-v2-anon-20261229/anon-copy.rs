// SPDX-License-Identifier: GPL-3.0-or-later
//! Dense 48 MiB fill, copy to a fresh destination, then verify all bytes.
//! Independent guest loops. No calls into a host memcpy or guest libc.
#![recursion_limit = "512"]
use std::{sync::Barrier, time::Instant};
use trames_engine::{Cpu as Backend, SliceOutcome};
use trames_execution::Registers;
use trames_jit_v2::{Cpu, Engine, Stats};
use trames_memory::{Memory, Permissions, PAGE_SIZE};

const PC: u64 = 0x10000;
const FROM: u64 = 16 << 20;
const SIZE: u64 = 48 << 20;
const TO: u64 = FROM + SIZE + (2 << 20);
const WORDS: [u32; 19] = [
    // Fill. stp x1,x2,[x0],#16 / add x1,x1,#1 / subs x3,x3,#1 / b.ne / svc.
    0xa8810801, 0x91000421, 0xf1000463, 0x54ffffa1, 0xd4000001,
    // Copy. ldp x4,x5,[x6],#16 / stp x4,x5,[x0],#16 / subs / b.ne / svc.
    0xa8c114c4, 0xa8811404, 0xf1000463, 0x54ffffa1, 0xd4000001,
    // Verify. ldp x4,x5,[x0],#16 / cmp x4,x1 / b.ne end / cmp x5,x2 /
    // b.ne end / add x1,x1,#1 / subs / b.ne / end: svc.
    0xa8c11404, 0xeb01009f, 0x540000c1, 0xeb0200bf, 0x54000081, 0x91000421, 0xf1000463, 0x54ffff21,
    0xd4000001,
];

fn sample(threads: usize, trial: usize) {
    let mut m = Memory::new(4usize << 30);
    for (base, len) in [(PC, 4 * PAGE_SIZE), (FROM, SIZE), (TO, SIZE)] {
        m.map(base, len, Permissions::RW).unwrap();
    }
    for (i, word) in WORDS.iter().enumerate() {
        m.write_array(PC + 4 * i as u64, word.to_le_bytes())
            .unwrap();
    }
    m.protect(PC, 4 * PAGE_SIZE, Permissions::RX).unwrap();
    let mut registry = Cpu::memory_context();
    Cpu::initialize_mm(&mut m).unwrap();
    let views: Vec<_> = (0..threads)
        .map(|_| {
            let mut view = m.parallel_view(&mut registry).unwrap();
            Cpu::bind_access(&mut view);
            view
        })
        .collect();
    let bytes = SIZE / threads as u64;
    let barrier = Barrier::new(threads);
    let results = std::thread::scope(|scope| {
        let workers: Vec<_> = views
            .into_iter()
            .enumerate()
            .map(|(i, mut view)| {
                let barrier = &barrier;
                scope.spawn(move || {
                    let mut engine = Engine::default();
                    engine.set_statistics(true);
                    let offset = i as u64 * bytes;
                    let mut results = Vec::new();
                    for (pc, dest) in [(PC, FROM), (PC + 20, TO), (PC + 40, TO)] {
                        let mut cpu = Cpu::new(pc, FROM);
                        let tag = (i as u64 + 1) << 48;
                        cpu.set_x(0, dest + offset);
                        cpu.set_x(1, tag);
                        cpu.set_x(2, !tag);
                        cpu.set_x(3, bytes / 16);
                        cpu.set_x(6, FROM + offset);
                        engine.stats = Stats::default();
                        barrier.wait();
                        let start = Instant::now();
                        loop {
                            match cpu.run_cooperative(&mut engine, &mut view, u64::MAX) {
                                SliceOutcome::Syscall { .. } => break,
                                SliceOutcome::Yield { .. } => (),
                                other => panic!("{other:?}"),
                            }
                        }
                        results.push((start.elapsed().as_nanos(), engine.stats));
                        assert_eq!(cpu.x(3), 0, "bad data at {:#x}", cpu.x(0) - 16);
                        assert_eq!(cpu.x(0), dest + offset + bytes);
                        if pc == PC + 20 {
                            assert_eq!(cpu.x(6), FROM + offset + bytes);
                        }
                    }
                    (results, engine)
                })
            })
            .collect();
        workers
            .into_iter()
            .map(|t| t.join().unwrap())
            .collect::<Vec<_>>()
    });
    m.publish_joined().unwrap();
    let charged = m.resident_bytes() / PAGE_SIZE as usize;
    let maps = std::fs::read_to_string("/proc/self/maps")
        .unwrap()
        .lines()
        .count();
    let elapsed = |n: usize| results.iter().map(|(s, _)| s[n].0).max().unwrap();
    let fill = elapsed(0);
    let copy = elapsed(1);
    let verify = elapsed(2);
    let count = |field: fn(Stats) -> u64| results.iter().map(|(s, _)| field(s[1].1)).sum::<u64>();
    let faults = count(|s| s.fastmem_faults);
    let projections = count(|s| s.fastmem_projections);
    let failures = count(|s| s.fastmem_projection_failures);
    let fallback = count(|s| s.fallback_instructions);
    let start = Instant::now();
    for at in [FROM, TO] {
        m.unmap(at, SIZE).unwrap();
    }
    assert!(m.resident_bytes() <= (4 * PAGE_SIZE) as usize);
    drop((m, registry, results));
    let cleanup = start.elapsed().as_nanos();
    println!("copy,{threads},{trial},{copy},{verify},{cleanup},{faults},{projections},{failures},{fallback},{charged},{maps},{fill}");
}

fn main() {
    assert!(trames_jit_v2::NATIVE_COMPILED);
    let trials = std::env::args()
        .nth(1)
        .map(|n| n.parse().unwrap())
        .unwrap_or(4);
    println!("case,threads,trial,write_ns,read_ns,cleanup_ns,faults,projections,failures,fallback,charged_pages,vmas,fill_ns");
    for trial in 0..trials {
        for threads in [1, 6] {
            sample(threads, trial);
        }
    }
}
