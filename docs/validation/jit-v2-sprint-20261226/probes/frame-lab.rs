// SPDX-License-Identifier: GPL-3.0-or-later
use std::time::Instant;
use trames_engine::{Cpu as Backend, SliceOutcome};
use trames_execution::Registers;
use trames_jit_v2::{Cpu, Engine};
use trames_memory::{Memory, Permissions, PAGE_SIZE};
fn main() {
    for pairs in [1usize, 2, 4] {
        let mut memory = Memory::default();
        memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        memory.map(0x2000, PAGE_SIZE, Permissions::RW).unwrap();
        let mut code = vec![0x94000020u32, 0xf1000400, 0x54ffffc1, 0xd4000001];
        code.resize(32, 0);
        code.extend([0xa9ba7bfd, 0x910003fd]);
        code.extend_from_slice(&[0xa90153f3, 0xa9025bf5, 0xa90363f7][..pairs - 1]);
        code.push(0x91000442);
        code.extend_from_slice(&[0xa94363f7, 0xa9425bf5, 0xa94153f3][4 - pairs..]);
        code.extend([0xa8c67bfd, 0xd65f03c0]);
        for (i, word) in code.into_iter().enumerate() {
            memory
                .write_array(0x1000 + i as u64 * 4, word.to_le_bytes())
                .unwrap();
        }
        memory.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
        let mut engine = Engine::default();
        let mut cpu = Cpu::new(0x1000, 0x2f00);
        for i in 0..5 {
            let iters = if i == 0 { 8 } else { 1 << 21 };
            cpu.set_pc(0x1000);
            cpu.set_x(0, iters);
            cpu.set_x(2, 0);
            for r in 19..=29 {
                cpu.set_x(r, (r as u64) * 17);
            }
            let start = Instant::now();
            let result = cpu.run_cooperative(&mut engine, &mut memory, u64::MAX);
            let ns = start.elapsed().as_nanos();
            assert!(matches!(result, SliceOutcome::Syscall { .. }), "{result:?}");
            assert_eq!(cpu.x(2), iters);
            assert_eq!(cpu.sp(), 0x2f00);
            for r in 19..=29 {
                assert_eq!(cpu.x(r), (r as u64) * 17);
            }
            println!("{pairs} {i} {ns}");
        }
    }
}
