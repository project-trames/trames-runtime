// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use std::cell::Cell;
use trames_memory::{Access, InstructionEpochs, MemoryError};
const WORDS: &str =
    include_str!("../../../../docs/validation/jit-no-fallback-20261128/rejected.words");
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
        panic!("untranslated encoding data read")
    }
    fn write(&mut self, _a: u64, _bytes: &[u8]) -> Result<(), MemoryError> {
        panic!("untranslated encoding data write")
    }
    fn check(&self, _a: u64, _len: usize, _access: Access) -> Result<(), MemoryError> {
        panic!("untranslated encoding permission query")
    }
    fn check_translation(&self, _a: u64) -> Result<(), MemoryError> {
        panic!("untranslated encoding data translation")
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
        panic!("untranslated encoding transaction")
    }
    fn exclusive_read(&mut self, _a: u64, _out: &mut [u8]) -> Result<u128, MemoryError> {
        panic!("untranslated encoding exclusive read")
    }
    fn exclusive_write(
        &mut self,
        _a: u64,
        _bytes: &[u8],
        _token: Option<u128>,
    ) -> Result<bool, MemoryError> {
        panic!("untranslated encoding exclusive write")
    }
}

#[test]
fn remaining_encodings_fault_from_native_cache_without_any_interpreter_entry() {
    if !NATIVE_COMPILED {
        return;
    }
    for (i, row) in WORDS.lines().enumerate() {
        let word = u32::from_str_radix(row, 16).unwrap();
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
            let budget = [1, 2, 64][if m.epochs { attempt } else { i % 3 }];
            let out = c.run_slice(&mut e, &mut m, budget);
            assert!(
                matches!(out,SliceOutcome::Fault(trames_engine::CpuFault::Instruction{pc:0x1000,instruction})if instruction==word),
                "{word:x}/{out:?}"
            );
            assert_eq!(c.architectural_state(), state);
            assert_eq!(c.fault_retired(), 0);
            assert_eq!(m.pages.get(), 1);
            assert_eq!(c.decode_stats().instructions, 0);
            assert_eq!(e.stats.fallback_instructions, 0);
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
                SliceOutcome::Fault(trames_engine::CpuFault::Instruction { pc: 0x1000, .. })
            ));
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
    }
    eprintln!(
        "Complete native error-cache samples: {} words",
        WORDS.lines().count()
    );
}
#[test]
fn unowned_faults_keep_dirty_banks_memory_callbacks_and_exact_prefix_retirement() {
    if !NATIVE_COMPILED {
        return;
    }
    let mut count = 0;
    for row in WORDS.lines().step_by(67) {
        let word = u32::from_str_radix(row, 16).unwrap();
        let mut words: Vec<_> = (0..31).map(|r| 0x91000400 | (r << 5) | r).collect();
        words.extend((0..32).map(|r| 0x4ea01c00 | (r << 16) | (r << 5) | r));
        words.extend_from_slice(&[0xb1000529, 0x1e622820, 0xf9400274, word]);
        let mut state = initial();
        state.registers[19] = 0x10000 - 1;
        for budget in [1, 3, 64] {
            for mode in [0, 1, 2] {
                let e = compare_memory_sequence_mode(&words, &state, budget, mode);
                assert_eq!(e.stats.fallback_instructions, 0, "{word:x}");
                count += 1;
            }
        }
    }
    eprintln!("No-fallback dirty-bank/callback/budget programs: {count}");
}
#[test]
fn native_unknown_faults_after_a_page_edge_retire_only_the_reached_prefix() {
    if !NATIVE_COMPILED {
        return;
    }
    for word in [0u32, 0x04000000, 0x80800000, 0x55000000, 0xf7ffffff] {
        for budget in [1, 64] {
            let mut a = memory(&[]);
            a.protect(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
            a.write_array(0x1ffc, 0xb1000529u32.to_le_bytes()).unwrap();
            a.write_array(0x2000, word.to_le_bytes()).unwrap();
            a.protect(0x1000, 2 * PAGE_SIZE, Permissions::RX).unwrap();
            let mut b = a.clone();
            let mut state = initial();
            state.pc = 0x1ffc;
            let mut c = Cpu::new(0, 0);
            let mut r = trames_interpreter::Cpu::new(0, 0);
            c.restore_architectural_state(&state);
            r.restore_architectural_state(&state);
            let mut e = crate::instrumented_engine();
            let mut ended = false;
            for _ in 0..3 {
                let x = c.run_slice(&mut e, &mut a, budget);
                let y = r.run_slice(&mut b, budget);
                assert_eq!(format!("{x:?}"), format!("{y:?}"));
                assert_eq!(c.architectural_state(), r.architectural_state());
                assert_eq!(c.fault_retired(), r.fault_retired());
                if matches!(x, SliceOutcome::Fault(_)) {
                    ended = true;
                    break;
                }
            }
            assert!(ended);
            assert_eq!(c.pc(), 0x2000);
            assert_eq!(c.decode_stats().instructions, 0);
            assert_eq!(e.stats.fallback_instructions, 0);
        }
    }
}
#[test]
fn all_native_error_nodes_survive_eviction_and_zero_budget_does_not_decode() {
    if !NATIVE_COMPILED {
        return;
    }
    let blocks = trames_jit::NATIVE_CACHE_CAPACITY + 2;
    let length = (blocks * 4).div_ceil(PAGE_SIZE as usize) as u64 * PAGE_SIZE;
    let mut m = Memory::default();
    m.map(0x1000, length, Permissions::RX).unwrap();
    let state = initial();
    let mut c = Cpu::new(0, 0);
    c.restore_architectural_state(&state);
    let mut e = crate::instrumented_engine();
    assert!(matches!(
        c.run_slice(&mut e, &mut m, 0),
        SliceOutcome::Yield { instructions: 0 }
    ));
    assert_eq!(e.compilation_stats().blocks, 0);
    assert_eq!(c.architectural_state(), state);
    for i in 0..blocks as u64 {
        c.set_pc(0x1000 + i * 4);
        assert!(matches!(
            c.run_slice(&mut e, &mut m, 1),
            SliceOutcome::Fault(trames_engine::CpuFault::Instruction { .. })
        ));
    }
    let before = e.compilation_stats().blocks;
    c.set_pc(0x1000);
    assert!(matches!(
        c.run_slice(&mut e, &mut m, 1),
        SliceOutcome::Fault(trames_engine::CpuFault::Instruction {
            pc: 0x1000,
            instruction: 0
        })
    ));
    assert_eq!(e.compilation_stats().blocks, before + 1);
    assert_eq!(c.decode_stats().instructions, 0);
    assert_eq!(e.stats.fallback_instructions, 0);
}
#[test]
fn compile_selected_interpreter_configuration_retains_its_original_execution() {
    if NATIVE_COMPILED {
        return;
    }
    let mut m = memory(&[0x91000400, 0xd4000001]);
    let mut c = Cpu::new(0x1000, 0x2000);
    let mut e = crate::instrumented_engine();
    assert!(matches!(
        c.run_slice(&mut e, &mut m, 64),
        SliceOutcome::Syscall { instructions: 2 }
    ));
    assert_eq!(c.x(0), 1);
    assert_eq!(e.stats.fallback_instructions, 2);
    assert_eq!(e.stats.native_instructions, 0);
}
