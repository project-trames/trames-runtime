// SPDX-License-Identifier: GPL-3.0-or-later
//! Reproducible code-cache stress: fixed arithmetic work spread across pages.
//! Prints cold/warm elapsed times and decoded counts; asserts guest results.
use std::time::Instant;
use trames_interpreter::{Cpu, Engine, SliceOutcome};
use trames_memory::{Memory, Permissions, PAGE_SIZE};
fn main() {
    const BASE: u64 = 0x10000;
    for pages in [16u64, 128, 512, 2048] {
        // Equal retired work; avoid sub-millisecond small-working-set timers.
        let rounds = 262144 / pages;
        let mut memory = Memory::default();
        memory
            .map(BASE, pages * PAGE_SIZE, Permissions::RW)
            .unwrap();
        for page in 0..pages {
            let base = BASE + page * PAGE_SIZE;
            let mut words = vec![0x91000400u32; 31]; // add x0,x0,#1
            if page + 1 < pages {
                words.push(0x14000000 | ((4096 - 31 * 4) / 4));
            } else {
                words.push(0xf1000442); // subs x2,x2,#1
                words.push(0x54000041); // b.ne +8
                words.push(0xd4000001); // svc
                let displacement = BASE.wrapping_sub(base + 34 * 4) as i64 / 4;
                words.push(0x14000000 | (displacement as u32 & 0x03ff_ffff));
            }
            for (i, word) in words.into_iter().enumerate() {
                memory
                    .write_array(base + i as u64 * 4, word.to_le_bytes())
                    .unwrap();
            }
        }
        memory
            .protect(BASE, pages * PAGE_SIZE, Permissions::RX)
            .unwrap();
        let mut cpu = Cpu::new(BASE, 0);
        let mut engine = Engine::default();
        for pass in 0..4 {
            cpu.pc = BASE;
            cpu.set_x(0, 0);
            cpu.set_x(2, rounds);
            let before = cpu.decode_stats();
            let start = Instant::now();
            let result =
                cpu.run_with_engine(&mut engine, &mut memory, rounds * (pages * 32 + 2) + 1);
            let elapsed = start.elapsed().as_nanos();
            assert!(
                matches!(result, SliceOutcome::Syscall { instructions } if instructions == rounds * (pages * 32 + 2)),
                "{result:?}"
            );
            assert_eq!(cpu.x(0), pages * 31 * rounds);
            let after = cpu.decode_stats();
            println!("{{\"pages\":{pages},\"pass\":{pass},\"ns\":{elapsed},\"lookups\":{},\"misses\":{},\"decoded\":{}}}", after.lookups-before.lookups, after.misses-before.misses, after.instructions-before.instructions);
        }
    }
}
