// SPDX-License-Identifier: GPL-3.0-or-later
//! Fixed cold decoded work, with a new worker cache on every traversal.
use std::time::Instant;
use trames_interpreter::{Cpu, Engine, SliceOutcome};
use trames_memory::{CpuMemory, Memory, Permissions, PAGE_SIZE};
const BASE: u64 = 0x10000;
fn measure(memory: &mut impl CpuMemory, pages: u64, mode: &str) {
    for sample in 0..5 {
        let mut elapsed = 0;
        let mut decoded = 0;
        for _ in 0..256 / pages {
            let mut cpu = Cpu::new(BASE, 0);
            let mut engine = Engine::default();
            let start = Instant::now();
            let result = cpu.run_with_engine(&mut engine, memory, pages * 1024 + 1);
            elapsed += start.elapsed().as_nanos();
            assert!(
                matches!(result, SliceOutcome::Syscall { instructions } if instructions == pages * 1024),
                "{result:?}"
            );
            assert_eq!(cpu.x(0), pages * 1023);
            decoded += cpu.decode_stats().instructions;
        }
        assert_eq!(decoded, 262144);
        println!("{{\"mode\":\"{mode}\",\"pages\":{pages},\"sample\":{sample},\"ns\":{elapsed},\"decoded\":{decoded}}}");
    }
}
fn main() {
    for pages in [1, 16, 128] {
        let mut memory = Memory::default();
        memory
            .map(BASE, pages * PAGE_SIZE, Permissions::RW)
            .unwrap();
        for page in 0..pages {
            let mut words = [0x91000400u32; 1024];
            words[1023] = if page + 1 == pages {
                0xd4000001
            } else {
                0x14000001
            };
            for (slot, word) in words.into_iter().enumerate() {
                memory
                    .write_array(
                        BASE + page * PAGE_SIZE + slot as u64 * 4,
                        word.to_le_bytes(),
                    )
                    .unwrap();
            }
        }
        memory
            .protect(BASE, pages * PAGE_SIZE, Permissions::RX)
            .unwrap();
        measure(&mut memory, pages, "serial");
        let mut view = memory.parallel_view(&mut Default::default()).unwrap();
        assert!(unsafe { trames_memory::parallel::View::try_private_epoch(&mut [&mut view]) });
        measure(&mut view, pages, "view");
    }
}
