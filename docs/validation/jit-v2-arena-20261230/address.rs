// SPDX-License-Identifier: GPL-3.0-or-later
//! Repeat a native guest loop using one base, unrelated bases or a dependency chain.
#![recursion_limit = "512"]
use std::time::Instant;
use trames_engine::{Cpu as Backend, SliceOutcome};
use trames_execution::Registers;
use trames_jit_v2::{Cpu, Engine, Stats};
use trames_memory::{Memory, Permissions};

const PC: u64 = 0x10000;
const START: u64 = 0x20000;
fn sample(kind: &str, n: u64) {
    let mut mm = Memory::default();
    mm.map(PC, 16384, Permissions::RW).unwrap();
    mm.map(START, 16384, Permissions::RW).unwrap();
    let mut code = Vec::<u32>::new();
    const RING: u64 = 131;
    for i in 0..RING {
        let target = START + 64 * i as u64;
        mm.write_array(
            target,
            (0x5100000000000000 | (START + (i as u64 + 1) % RING * 64)).to_le_bytes(),
        )
        .unwrap();
    }
    for i in 0..8 {
        code.push(match kind {
            "same" => 0xf9400000 | (i * 8 << 10) | (1 << 5) | (19 + i),
            "parallel" => 0xf9400000 | ((i + 1) << 5) | (19 + i),
            "chase" => 0xf9400021,
            _ => unreachable!(),
        });
    }
    code.extend([0xf1000400, 0x54fffee1, 0xd4000001]);
    for (i, w) in code.iter().enumerate() {
        mm.write_array(PC + i as u64 * 4, w.to_le_bytes()).unwrap();
    }
    mm.protect(PC, 16384, Permissions::RX).unwrap();
    let mut reg = Cpu::memory_context();
    Cpu::initialize_mm(&mut mm).unwrap();
    let mut view = mm.parallel_view(&mut reg).unwrap();
    Cpu::bind_access(&mut view);
    let mut engine = Engine::default();
    engine.set_statistics(true);
    for iteration in 0..5 {
        let mut cpu = Cpu::new(PC, 0x23ff0);
        cpu.set_x(0, if iteration == 0 { 1000 } else { n });
        for j in 0..8usize {
            cpu.set_x(1 + j, 0x5100000000000000 | (START + 64 * j as u64));
        }
        engine.stats = Stats::default();
        let start = Instant::now();
        loop {
            match cpu.run_cooperative(&mut engine, &mut view, u64::MAX) {
                SliceOutcome::Syscall { .. } => break,
                SliceOutcome::Yield { .. } => (),
                err => panic!("{err:?}"),
            }
        }
        let ns = start.elapsed().as_nanos();
        assert_eq!(cpu.x(0), 0);
        for i in 0..8usize {
            if kind == "chase" {
                assert_eq!(
                    cpu.x(1),
                    0x5100000000000000
                        | (START + (8 * if iteration == 0 { 1000 } else { n }) % RING * 64)
                );
            } else {
                assert_eq!(
                    cpu.x(19 + i),
                    0x5100000000000000 | (START + 64 * ((i as u64 + 1) % RING))
                );
            }
        }
        let st = engine.stats;
        assert!(st.native_entries > 0);
        assert_eq!(st.fallback_instructions, 0);
        if iteration > 0 {
            assert_eq!(st.fastmem_faults, 0);
            println!("kind={kind} loads={} time_ns={ns}", 8 * n);
        }
    }
    Cpu::finish_execution(&mut engine);
    drop(view);
    mm.publish_joined().unwrap();
}
fn main() {
    let n = std::env::args()
        .nth(1)
        .map(|v| v.parse().unwrap())
        .unwrap_or(2_500_000);
    assert!(n > 0 && n <= u64::MAX / 8);
    for k in ["same", "parallel", "chase"] {
        sample(k, n);
    }
}
