// SPDX-License-Identifier: GPL-3.0-or-later
#![recursion_limit = "512"]
use std::time::Instant;
use trames_engine::{Cpu as Backend, SliceOutcome};
use trames_execution::Registers;
use trames_jit_v2::{Cpu, Engine};
use trames_memory::{Memory, Permissions, PAGE_SIZE};
fn main() {
    for (case, vector, mask) in [(0, false, 0), (1, false, 255), (2, true, 0), (3, true, 255)] {
        let mut m = Memory::default();
        m.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        m.map(0x20_0000, PAGE_SIZE * 257, Permissions::RW).unwrap();
        let store = if vector { 0xad000420 } else { 0xa9001020 };
        // Fill q0 and q1, then loop through one or 256 adjacent page boundaries.
        for (n, w) in [
            0x4f05e4a0u32,
            0x4f02e741,
            0x8a050001,
            0x8b013101,
            store,
            0xf1000400,
            0x54ffff81,
            0xd4000001,
        ]
        .into_iter()
        .enumerate()
        {
            m.write_array(0x1000 + n as u64 * 4, w.to_le_bytes())
                .unwrap();
        }
        m.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
        let mut registry = Cpu::memory_context();
        Cpu::initialize_mm(&mut m).unwrap();
        let mut view = m.parallel_view(&mut registry).unwrap();
        Cpu::bind_access(&mut view);
        let mut engine = Engine::default();
        let mut cpu = Cpu::new(0x1000, 0x200000);
        let base = if vector { 0x20_0ff0 } else { 0x20_0ff8 };
        for r in 2..31 {
            cpu.set_x(r, (r as u64) * 0x0101_0101_0101_0101);
        }
        cpu.set_x(5, mask);
        cpu.set_x(8, base);
        for i in 0..5 {
            let iters = if i == 0 { 512 } else { 1 << 17 };
            cpu.set_pc(0x1000);
            cpu.set_x(0, iters);
            let start = Instant::now();
            let result = cpu.run_cooperative(&mut engine, &mut view, u64::MAX);
            let ns = start.elapsed().as_nanos();
            assert!(matches!(result, SliceOutcome::Syscall { .. }), "{result:?}");
            assert_eq!(cpu.x(0), 0);
            assert_eq!(cpu.x(1), base + ((mask & 1) << 12));
            assert_eq!(cpu.sp(), 0x200000);
            for r in 2..31 {
                let value = match r {
                    5 => mask,
                    8 => base,
                    _ => (r as u64) * 0x0101_0101_0101_0101,
                };
                assert_eq!(cpu.x(r), value);
            }
            println!("{case} {i} {ns}");
        }
        drop(view);
        m.publish_joined().unwrap();
        for j in 0..=mask {
            let addr = base + (j << 12);
            if vector {
                assert_eq!(m.read_array::<16>(addr).unwrap(), [0xa5; 16]);
                assert_eq!(m.read_array::<16>(addr + 16).unwrap(), [0x5a; 16]);
            } else {
                let last = if j == 0 { mask + 1 } else { j };
                assert_eq!(m.read_array::<8>(addr).unwrap(), last.to_le_bytes());
                assert_eq!(m.read_array::<8>(addr + 8).unwrap(), [4; 8]);
            }
        }
    }
}
