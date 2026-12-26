// SPDX-License-Identifier: GPL-3.0-or-later
use std::time::Instant;
use trames_engine::{Cpu as Backend, SliceOutcome};
use trames_execution::Registers;
use trames_jit_v2::{Cpu, Engine};
use trames_memory::{Memory, Permissions, PAGE_SIZE};

fn main() {
    for bases in [1u32, 2, 4] {
        let mut memory = Memory::default();
        memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        memory.map(0x2000, PAGE_SIZE, Permissions::RW).unwrap();
        let mut code = Vec::new();
        let mut expected = 0;
        for k in 0u32..16 {
            let b = k % bases;
            let value = 17 * u64::from(b) + u64::from(k) + 3;
            memory
                .write_array(0x2000 + u64::from(b * 128 + k * 8), value.to_le_bytes())
                .unwrap();
            expected += value;
            code.push(0xf9400002 | ((8 + b) << 5) | (k << 10)); // LDR X2,[Xn,#8*k]
            code.push(0x8b0200e7); // ADD X7,X7,X2
        }
        code.extend([0xf1000400, 0x54fffbe1, 0xd4000001]); // SUBS X0,X0,#1; B.NE -132; SVC
        for (i, word) in code.into_iter().enumerate() {
            memory
                .write_array(0x1000 + i as u64 * 4, word.to_le_bytes())
                .unwrap();
        }
        memory.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
        let mut engine = Engine::default();
        let mut cpu = Cpu::new(0x1000, 0x2f00);
        for i in 0..5 {
            let iters = if i == 0 { 8 } else { 1 << 20 };
            cpu.set_pc(0x1000);
            cpu.set_x(0, iters);
            cpu.set_x(7, 0);
            for r in 8..12 {
                cpu.set_x(r, 0x2000 + (r as u64 - 8) * 128);
            }
            let start = Instant::now();
            let result = cpu.run_cooperative(&mut engine, &mut memory, u64::MAX);
            let ns = start.elapsed().as_nanos();
            assert!(matches!(result, SliceOutcome::Syscall { .. }), "{result:?}");
            assert_eq!(cpu.x(7), iters * expected);
            assert_eq!(cpu.x(0), 0);
            assert_eq!(cpu.sp(), 0x2f00);
            println!("{bases} {i} {ns}");
        }
    }
}
