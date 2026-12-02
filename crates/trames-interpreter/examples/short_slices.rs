// SPDX-License-Identifier: GPL-3.0-or-later
//! Fixed short CPU slices over the same live admitted View.
use std::time::Instant;
use trames_engine::Cpu as _;
use trames_interpreter::{Cpu, Engine, SliceOutcome};
use trames_memory::{CpuMemory, Memory, Permissions, PAGE_SIZE};
fn main() {
    for pages in [1u64, 8, 32] {
        let mut memory = Memory::default();
        memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        memory
            .map(0x10000, pages * PAGE_SIZE, Permissions::RW)
            .unwrap();
        for page in 0..pages {
            memory
                .write_array(0x10000 + page * PAGE_SIZE, (page + 7).to_le_bytes())
                .unwrap();
            memory
                .write_array(0x1000 + page * 8, 0xf9400020u32.to_le_bytes())
                .unwrap();
            memory
                .write_array(0x1004 + page * 8, 0x91400421u32.to_le_bytes())
                .unwrap();
        }
        memory
            .write_array(0x1000 + pages * 8, 0xd4000001u32.to_le_bytes())
            .unwrap();
        memory.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
        let mut view = memory.parallel_view(&mut Default::default()).unwrap();
        assert!(unsafe { trames_memory::parallel::View::try_private_epoch(&mut [&mut view]) });
        let mut cpu = Cpu::new(0x1000, 0);
        let mut engine = Engine::default();
        let retired = pages * 2 + 1;
        let slices = 1_048_576 / retired;
        for sample in 0..5 {
            let start = Instant::now();
            for _ in 0..slices {
                cpu.set_pc(0x1000);
                cpu.set_x(1, 0x10000);
                let result = cpu.run_with_engine(&mut engine, &mut view, retired + 1);
                assert!(
                    matches!(result, SliceOutcome::Syscall { instructions } if instructions == retired)
                );
                assert_eq!(cpu.x(0), pages + 6);
            }
            println!("{{\"pages\":{pages},\"sample\":{sample},\"slices\":{slices},\"instructions\":{},\"ns\":{}}}", slices * retired, start.elapsed().as_nanos());
        }
        assert_eq!(view.read_array::<8>(0x10000).unwrap(), 7u64.to_le_bytes());
    }
}
