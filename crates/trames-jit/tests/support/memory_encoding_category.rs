// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use std::cell::Cell;
use trames_memory::{Access, InstructionEpochs, MemoryError};
const REJECTED: &str =
    include_str!("../../../../docs/validation/jit-memory-encoding-20261128/rejected.words");
const CORRECTED: &str = include_str!(
    "../../../../docs/validation/jit-memory-encoding-20261128/reference-corrections.words"
);
fn install(m: &mut Memory, words: &[u32]) {
    m.protect(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
    for (i, w) in words.iter().enumerate() {
        m.write_array(0x1000 + 4 * i as u64, w.to_le_bytes())
            .unwrap();
    }
    m.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
}
struct Traced {
    memory: Memory,
    pages: Cell<u64>,
    fetches: Cell<u64>,
    limit: Cell<u64>,
    epochs: bool,
}
impl CpuMemory for Traced {
    fn mapped_at_or_after(&self, a: u64) -> bool {
        self.memory.mapped_at_or_after(a)
    }
    fn read(&self, _a: u64, _out: &mut [u8]) -> Result<(), MemoryError> {
        panic!("invalid load/store data read")
    }
    fn write(&mut self, _a: u64, _bytes: &[u8]) -> Result<(), MemoryError> {
        panic!("invalid load/store data write")
    }
    fn check(&self, _a: u64, _len: usize, _access: Access) -> Result<(), MemoryError> {
        panic!("invalid load/store permission query")
    }
    fn check_translation(&self, _a: u64) -> Result<(), MemoryError> {
        panic!("invalid load/store data translation")
    }
    fn fetch_u32(&self, a: u64) -> Result<u32, MemoryError> {
        self.fetches.set(self.fetches.get() + 1);
        self.memory.fetch_u32(a)
    }
    fn instruction_identity(&self) -> (u64, u64, u64) {
        self.memory.instruction_identity()
    }
    fn instruction_page_identity(&self, a: u64) -> Result<(u64, u64, u64), MemoryError> {
        self.pages.set(self.pages.get() + 1);
        assert!(
            self.pages.get() <= self.limit.get(),
            "extra decoder page query: interpreter fault entry"
        );
        self.memory.instruction_page_identity(a)
    }
    fn instruction_epochs(&self) -> Option<InstructionEpochs<'_>> {
        if self.epochs {
            self.memory.instruction_epochs()
        } else {
            None
        }
    }
    fn atomic_update<T>(
        &mut self,
        _a: u64,
        _len: usize,
        _f: impl FnOnce(&mut [u8]) -> (T, bool),
    ) -> Result<T, MemoryError> {
        panic!("invalid load/store transaction")
    }
    fn exclusive_read(&mut self, _a: u64, _out: &mut [u8]) -> Result<u128, MemoryError> {
        panic!("invalid load/store exclusive read")
    }
    fn exclusive_write(
        &mut self,
        _a: u64,
        _bytes: &[u8],
        _token: Option<u128>,
    ) -> Result<bool, MemoryError> {
        panic!("invalid load/store exclusive write")
    }
}

#[test]
fn rejected_memory_words_fault_directly_in_cold_and_warm_caches_with_original_page_authority() {
    if !NATIVE_COMPILED {
        return;
    }
    let mut count = 0;
    for (i, row) in REJECTED.lines().chain(CORRECTED.lines()).enumerate() {
        let word = u32::from_str_radix(row.split_whitespace().next().unwrap(), 16).unwrap();
        let mut m = Traced {
            memory: memory(&[word]),
            pages: Cell::new(0),
            fetches: Cell::new(0),
            limit: Cell::new(1),
            epochs: i % 2 != 0,
        };
        let state = initial();
        let mut c = Cpu::new(0, 0);
        c.restore_architectural_state(&state);
        let mut e = crate::instrumented_engine();
        for attempt in 0..3 {
            let before = (m.fetches.get(), e.compilation_stats().blocks);
            if attempt != 0 && before.1 == 0 {
                break;
            }
            let budget = [1, 2, 64][if m.epochs { attempt } else { i % 3 }];
            let out = c.run_slice(&mut e, &mut m, budget);
            assert!(
                matches!(out,SliceOutcome::Fault(trames_engine::CpuFault::Instruction{pc:0x1000,instruction})if instruction==word),
                "{word:x}/{out:?}"
            );
            assert_eq!(c.architectural_state(), state);
            assert_eq!(c.fault_retired(), 0);
            assert_eq!(m.pages.get(), 1);
            if attempt != 0 {
                assert_eq!((m.fetches.get(), e.compilation_stats().blocks), before);
            }
        }
        if i % 97 == 0 {
            m.limit.set(u64::MAX);
            install(&mut m.memory, &[0x91000400, 0xd4000001]);
            assert!(matches!(
                c.run_slice(&mut e, &mut m, 64),
                SliceOutcome::Syscall { instructions: 2 }
            ));
            c.restore_architectural_state(&state);
            install(&mut m.memory, &[word]);
            assert!(matches!(
                c.run_slice(&mut e, &mut m, 64),
                SliceOutcome::Fault(trames_engine::CpuFault::Instruction { .. })
            ));
            c.set_pc(0x1000);
            m.memory
                .protect(0x1000, PAGE_SIZE, Permissions::RW)
                .unwrap();
            assert!(matches!(
                c.run_slice(&mut e, &mut m, 64),
                SliceOutcome::Fault(trames_engine::CpuFault::Memory { pc: 0x1000, .. })
            ));
        }
        assert_eq!(e.stats.fallback_instructions, 0);
        assert_eq!(c.decode_stats().instructions, 0);
        count += 1;
    }
    eprintln!("Load/store error cold/warm/page-identity words: {count}");
}
#[test]
fn memory_decode_errors_keep_dirty_registers_callback_progress_and_valid_neighbors_native() {
    if !NATIVE_COMPILED {
        return;
    }
    let mut count = 0;
    for row in CORRECTED.lines().step_by(31) {
        let word = u32::from_str_radix(row.split_whitespace().next().unwrap(), 16).unwrap();
        let neighbor = if word & 0xffe00000 == 0xf8800000 {
            word & !0xc00
        } else if word & 0xffc00000 == 0x68400000 {
            (word & !((3 << 23) | (31 << 10))) | (2 << 23) | (2 << 10)
        } else {
            (word & !(31 << 10)) | (2 << 10)
        };
        for target in [word, neighbor] {
            let mut words: Vec<_> = (0..31).map(|r| 0x91000400 | (r << 5) | r).collect();
            words.extend((0..32).map(|r| 0x4ea01c00 | (r << 16) | (r << 5) | r));
            words.extend_from_slice(&[0xb1000529, 0x1e622820, 0xf9400274, target, 0xd4000001]);
            let mut state = initial();
            state.registers[19] = 0x10000 - 1;
            state.registers[1] = 0x10800 - 1;
            for budget in [1, 3, 64] {
                for mode in [0, 1, 2] {
                    let e = compare_memory_sequence_mode(&words, &state, budget, mode);
                    assert_eq!(e.stats.fallback_instructions, 0, "{target:x}");
                    count += 1;
                }
            }
        }
    }
    eprintln!("Memory error/allocated-neighbor dirty-bank/callback/budget programs: {count}");
}

#[test]
fn decode_fault_keeps_the_original_reservation_for_explicit_cpu_resumption() {
    if !NATIVE_COMPILED {
        return;
    }
    for word in [0x08000000, 0x0c00f020, 0x68400820, 0xf8800420, 0x2d400020] {
        for budget in [1, 64] {
            let words = [0xc85f7c40, word, 0xc8017c40, 0xd4000001];
            let mut a = memory(&words);
            a.map(0x10000, PAGE_SIZE, Permissions::RW).unwrap();
            a.write_array(0x10000, 123u64.to_le_bytes()).unwrap();
            let mut b = a.clone();
            let mut state = initial();
            state.registers[2] = 0x10000;
            let mut native = Cpu::new(0, 0);
            let mut reference = trames_interpreter::Cpu::new(0, 0);
            native.restore_architectural_state(&state);
            reference.restore_architectural_state(&state);
            let mut engine = crate::instrumented_engine();
            let mut faulted = false;
            for _ in 0..4 {
                let x = native.run_slice(&mut engine, &mut a, budget);
                let y = reference.run_slice(&mut b, budget);
                assert_eq!(format!("{x:?}"), format!("{y:?}"));
                assert_eq!(
                    native.architectural_state(),
                    reference.architectural_state()
                );
                assert_eq!(native.fault_retired(), reference.fault_retired());
                if matches!(x, SliceOutcome::Fault(_)) {
                    faulted = true;
                    break;
                }
            }
            assert!(faulted);
            assert_eq!(native.pc(), 0x1004);
            native.set_pc(0x1008);
            reference.pc = 0x1008;
            let mut ended = false;
            for _ in 0..4 {
                let x = native.run_slice(&mut engine, &mut a, budget);
                let y = reference.run_slice(&mut b, budget);
                assert_eq!(format!("{x:?}"), format!("{y:?}"));
                let mut actual = native.architectural_state();
                let expected = reference.architectural_state();
                assert!(matches!(actual.registers[1], 0 | 1));
                assert!(matches!(expected.registers[1], 0 | 1));
                // A real SC may fail spuriously; do not promise its winner.
                actual.registers[1] = expected.registers[1];
                assert_eq!(actual, expected);
                if matches!(x, SliceOutcome::Syscall { .. }) {
                    ended = true;
                    break;
                }
            }
            assert!(ended);
            assert!(matches!(native.x(1), 0 | 1));
            assert_eq!(
                a.read_array::<8>(0x10000).unwrap(),
                b.read_array::<8>(0x10000).unwrap()
            );
            assert_eq!(engine.stats.fallback_instructions, 0);
            assert_eq!(native.decode_stats().instructions, 0);
        }
    }
}
