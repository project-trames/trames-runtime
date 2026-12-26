// SPDX-License-Identifier: GPL-3.0-or-later
use std::time::Instant;
use trames_engine::{Cpu as Backend, SliceOutcome};
use trames_execution::Registers;
use trames_jit_v2::{Cpu, Engine};
use trames_memory::{Memory, Permissions, PAGE_SIZE};
fn main() {
    for count in [64u64, 256, 1024, 4096] {
        let mut memory = Memory::default();
        let bytes = count * 128;
        let code = 0x1000000u64;
        let data = 0x010000u64;
        memory.map(data, PAGE_SIZE, Permissions::RW).unwrap();
        for n in 0..4 {
            memory
                .write_array(data + n * 8, (n + 1).to_le_bytes())
                .unwrap();
        }
        memory.map(code, bytes, Permissions::RW).unwrap();
        for i in 0..count {
            let pc = code + i * 128;
            let mut words = vec![
                0xf9400022u32,
                0xf9400423,
                0xf9400824,
                0xf9400c25,
                0x8b0200c6,
                0x8b0300c6,
                0x8b0400c6,
                0x8b0500c6,
            ];
            if i + 1 < count {
                words.push(0x14000018);
            } else {
                words.push(0xf1000400);
                let delta = (code as i64 - pc as i64 - 36) / 4;
                words.push(0x54000001 | ((delta as u32 & 0x7ffff) << 5));
                words.push(0xd4000001);
            }
            for (n, word) in words.into_iter().enumerate() {
                memory
                    .write_array(pc + n as u64 * 4, word.to_le_bytes())
                    .unwrap();
            }
        }
        memory.protect(code, bytes, Permissions::RX).unwrap();
        let mut engine = Engine::default();
        let mut cpu = Cpu::new(code, data + PAGE_SIZE);
        for i in 0..5 {
            let cycles = if i == 0 { 1 } else { (1 << 22) / count };
            cpu.set_pc(code);
            cpu.set_x(0, cycles);
            cpu.set_x(1, data);
            cpu.set_x(6, 0);
            let start = Instant::now();
            let result = cpu.run_cooperative(&mut engine, &mut memory, u64::MAX);
            let ns = start.elapsed().as_nanos();
            assert!(matches!(result, SliceOutcome::Syscall { .. }), "{result:?}");
            assert_eq!(cpu.x(6), 10 * cycles * count);
            println!("{count} {i} {ns}");
        }
    }
}
