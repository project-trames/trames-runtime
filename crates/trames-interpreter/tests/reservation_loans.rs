// SPDX-License-Identifier: GPL-3.0-or-later
//! Compare cached page loans with the public one-instruction architectural oracle.
use trames_interpreter::{Cpu, Engine, Event, SliceOutcome};
use trames_memory::{CpuMemory, Memory, Permissions, PAGE_SIZE};
fn memory(words: &[u32]) -> Memory {
    let mut memory = Memory::default();
    memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
    memory.map(0x2000, PAGE_SIZE, Permissions::RW).unwrap();
    for (index, &word) in words.iter().enumerate() {
        memory
            .write_array(0x1000 + index as u64 * 4, word.to_le_bytes())
            .unwrap();
    }
    memory.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
    memory.write_array(0x2000, 9u64.to_le_bytes()).unwrap();
    memory
}
fn reference(cpu: &mut Cpu, memory: &mut Memory, budget: u64) -> SliceOutcome {
    for retired in 0..budget {
        match cpu.step(memory).expect("valid reservation fixture") {
            Event::Continue => {}
            Event::Syscall => {
                return SliceOutcome::Syscall {
                    instructions: retired + 1,
                }
            }
            other => panic!("unexpected fixture event {other:?}"),
        }
    }
    SliceOutcome::Yield {
        instructions: budget,
    }
}
fn compare(
    actual: &mut impl CpuMemory,
    expected: &mut Memory,
    writes_reserved: bool,
    other: u64,
    budget: u64,
) {
    let mut engine = Engine::default();
    let mut cpu = Cpu::new(0x1000, 0);
    let mut oracle = Cpu::new(0x1000, 0);
    for warm in 0..2 {
        for state in [&mut cpu, &mut oracle] {
            state.pc = 0x1000;
            state.set_x(1, 0x2000);
            state.set_x(2, 77);
            state.set_x(3, other);
            state.set_x(4, u32::MAX as u64);
        }
        loop {
            let actual = cpu.run_with_engine(&mut engine, actual, budget);
            let expected = reference(&mut oracle, expected, budget);
            assert_eq!(format!("{actual:?}"), format!("{expected:?}"));
            assert_eq!(
                cpu.architectural_state(),
                oracle.architectural_state(),
                "warm={warm} overlap={writes_reserved} other={other:x} budget={budget}"
            );
            if matches!(actual, SliceOutcome::Syscall { .. }) {
                break;
            }
        }
        assert_eq!(cpu.x(4), writes_reserved as u64);
        assert_eq!(
            actual.read_array::<8>(0x2000).unwrap(),
            expected.read_array::<8>(0x2000).unwrap()
        );
    }
}
#[test]
fn write_page_admission_preserves_active_16b_reservations() {
    for writes_reserved in [false, true] {
        let mut words = vec![0xc85f7c20, 0xf9000062]; // LDXR A; STR unrelated B.
        if writes_reserved {
            words.push(0xf9000022);
        } // STR A must invalidate.
        words.extend([0xc8047c22, 0xd4000001]); // STXR w4; SVC.
        for budget in [1, 2048] {
            for other in [0x2010, 0x2040] {
                let mut actual = memory(&words);
                let mut expected = memory(&words);
                compare(&mut actual, &mut expected, writes_reserved, other, budget);
                let mut root = memory(&words);
                let mut expected = memory(&words);
                let mut view = root.parallel_view(&mut Default::default()).unwrap();
                assert!(unsafe {
                    trames_memory::parallel::View::try_private_epoch(&mut [&mut view])
                });
                assert!(view.interpreter_available());
                compare(&mut view, &mut expected, writes_reserved, other, budget);
            }
        }
    }
}
