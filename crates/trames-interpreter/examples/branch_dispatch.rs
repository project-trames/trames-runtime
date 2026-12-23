// SPDX-License-Identifier: GPL-3.0-or-later
//! Fixed taken-branch work. Exact retirement/register checks precede reporting.
use std::time::Instant;
use trames_engine::Cpu as _;
use trames_interpreter::{Cpu, Engine, SliceOutcome};
use trames_memory::{Memory, Permissions, PAGE_SIZE};
fn main() {
    let mut modes = ["flags", "compare", "forward", "crosspage"];
    if std::env::args().any(|arg| arg == "--reverse") {
        modes.reverse();
    }
    for mode in modes {
        for cooperative in [false, true] {
            let base = 0x10000;
            let mut memory = Memory::default();
            memory.map(base, 2 * PAGE_SIZE, Permissions::RW).unwrap();
            let (words, offset, per_loop) = match mode {
                "flags" => (vec![0xf1000442, 0x54ffffe1, 0xd4000001], 0, 2),
                "compare" => (vec![0xd1000442, 0xb5ffffe2, 0xd4000001], 0, 2),
                "forward" => (
                    vec![0x14000002, 0, 0xf1000442, 0x54ffffa1, 0xd4000001],
                    0,
                    3,
                ),
                _ => {
                    memory
                        .write_array(base, 0x14000400u32.to_le_bytes())
                        .unwrap();
                    (vec![0xf1000442, 0x54ff7fe1, 0xd4000001], PAGE_SIZE, 3)
                }
            };
            for (i, word) in words.into_iter().enumerate() {
                memory
                    .write_array(base + offset + i as u64 * 4, u32::to_le_bytes(word))
                    .unwrap();
            }
            memory
                .protect(base, 2 * PAGE_SIZE, Permissions::RX)
                .unwrap();
            let mut view = memory.parallel_view(&mut Default::default()).unwrap();
            assert!(unsafe { trames_memory::parallel::View::try_private_epoch(&mut [&mut view]) });
            let mut cpu = Cpu::new(base, 0);
            cpu.set_interpreter_cooperative(cooperative);
            let mut engine = Engine::default();
            let loops = 1_048_576;
            let expected = loops * per_loop + 1;
            for sample in 0..5 {
                cpu.pc = base;
                cpu.set_x(2, loops);
                let start = Instant::now();
                let result =
                    cpu.run_scheduled(&mut engine, &mut view, Some(expected + 1), !cooperative);
                let ns = start.elapsed().as_nanos();
                assert!(
                    matches!(result, SliceOutcome::Syscall { instructions } if instructions == expected),
                    "{mode}: {result:?}"
                );
                assert_eq!(cpu.x(2), 0);
                assert_eq!(
                    cpu.pc,
                    base + offset + if mode == "forward" { 20 } else { 12 }
                );
                println!("{{\"mode\":\"{mode}\",\"cooperative\":{cooperative},\"sample\":{sample},\"instructions\":{expected},\"ns\":{ns}}}");
            }
        }
    }
}
