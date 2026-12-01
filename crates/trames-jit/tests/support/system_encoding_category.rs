// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use std::cell::Cell;
use std::collections::BTreeSet;
use trames_memory::{Access, InstructionEpochs, MemoryError};
const CATEGORY: &str =
    include_str!("../../../../docs/validation/jit-system-encoding-20261128/category.words");
fn install(m: &mut Memory, words: &[u32]) {
    m.protect(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
    for (i, w) in words.iter().enumerate() {
        m.write_array(0x1000 + 4 * i as u64, w.to_le_bytes())
            .unwrap();
    }
    m.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
}
fn supported(word: u32) -> bool {
    let host = <Cpu as Backend>::features();
    match word {
        _ if matches!(word & !31, 0xd53b2400 | 0xd53b2420) => host.hwcap2 & (1 << 16) != 0,
        0xd500401f => host.hwcap & (1 << 27) != 0,
        0xd500403f | 0xd500405f => host.hwcap2 & (1 << 7) != 0,
        0xd50330ff => host.hwcap & (1 << 29) != 0,
        _ => true,
    }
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
        panic!("invalid system data read")
    }
    fn write(&mut self, _a: u64, _bytes: &[u8]) -> Result<(), MemoryError> {
        panic!("invalid system data write")
    }
    fn check(&self, _a: u64, _len: usize, _access: Access) -> Result<(), MemoryError> {
        panic!("invalid system permission query")
    }
    fn check_translation(&self, _a: u64) -> Result<(), MemoryError> {
        panic!("invalid system data translation")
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
        panic!("invalid system transaction")
    }
    fn exclusive_read(&mut self, _a: u64, _out: &mut [u8]) -> Result<u128, MemoryError> {
        panic!("invalid system exclusive read")
    }
    fn exclusive_write(
        &mut self,
        _a: u64,
        _bytes: &[u8],
        _token: Option<u128>,
    ) -> Result<bool, MemoryError> {
        panic!("invalid system exclusive write")
    }
}

#[test]
fn full_system_profile_preserves_dirty_banks_callbacks_and_precise_budget_boundaries() {
    if !NATIVE_COMPILED {
        return;
    }
    let mut count = 0;
    for row in CATEGORY.lines() {
        let f: Vec<_> = row.split_whitespace().collect();
        let word = u32::from_str_radix(f[0], 16).unwrap();
        if f[1] == "read" && (f[2].starts_with("cnt") || f[2].starts_with("rnd")) {
            continue;
        }
        if !supported(word) {
            continue;
        }
        let reg: usize = f[3].parse().unwrap();
        let mut words: Vec<_> = (0..31).map(|r| 0x91000400 | (r << 5) | r).collect();
        words.extend((0..32).map(|r| 0x4ea01c00 | (r << 16) | (r << 5) | r));
        words.extend_from_slice(&[0xb1000529, 0x1e622820, 0xf9400274, word, 0xd4000001]);
        let mut state = initial();
        state.registers[19] = 0x10000 - 1;
        if f[1] == "cache" && reg != 31 {
            state.registers[reg] = 0x10037 - 1;
        }
        for budget in [1, 3, 64] {
            for mode in [0, 1, 2] {
                let e = compare_memory_sequence_mode(&words, &state, budget, mode);
                assert_eq!(e.stats.fallback_instructions, 0, "{row}");
                count += 1;
            }
        }
    }
    eprintln!("System profile dirty-prefix/callback/budget programs: {count}");
}
#[test]
fn every_system_hint_is_a_state_preserving_native_boundary_in_the_current_profile() {
    for immediate in 0..128 {
        for flags in 0..16 {
            let word = 0xd503201f | (immediate << 5);
            let mut m = memory(&[word, 0xd4000001]);
            let mut state = initial();
            state.nzcv = flags << 28;
            let mut c = Cpu::new(0, 0);
            c.restore_architectural_state(&state);
            let mut e = crate::instrumented_engine();
            let out = c.run_slice(&mut e, &mut m, 1);
            assert!(
                matches!(out, SliceOutcome::Yield { instructions: 1 }),
                "{word:x}/{out:?}"
            );
            state.pc += 4;
            assert_eq!(c.architectural_state(), state, "{word:x}");
            assert_eq!(m.fetch_u32(0x1000).unwrap(), word);
            if NATIVE_COMPILED {
                assert_eq!(e.stats.fallback_instructions, 0);
            }
        }
    }
}
#[test]
fn all_system_counter_random_operands_preserve_unrelated_banks_or_exact_host_rejection() {
    if !NATIVE_COMPILED {
        return;
    }
    for row in CATEGORY.lines() {
        let f: Vec<_> = row.split_whitespace().collect();
        if f[1] != "read" || !(f[2].starts_with("cnt") || f[2].starts_with("rnd")) {
            continue;
        }
        let word = u32::from_str_radix(f[0], 16).unwrap();
        let reg: usize = f[3].parse().unwrap();
        let mut m = memory(&[0xd5033fdf, word, 0xd4000001]);
        let mut state = initial();
        let mut c = Cpu::new(0, 0);
        let mut e = crate::instrumented_engine();
        c.restore_architectural_state(&state);
        let before = trames_interpreter::counter::read();
        let out = c.run_slice(&mut e, &mut m, 64);
        let after = trames_interpreter::counter::read();
        if supported(word) {
            assert!(
                matches!(out, SliceOutcome::Syscall { instructions: 3 }),
                "{row}/{out:?}"
            );
            state.pc += 12;
            if f[2].starts_with("rnd") {
                let actual = c.architectural_state();
                assert!(matches!(actual.nzcv, 0 | 0x40000000));
                state.nzcv = actual.nzcv;
                if reg != 31 {
                    if actual.nzcv == 0x40000000 {
                        assert_eq!(actual.registers[reg], 0);
                    }
                    state.registers[reg] = actual.registers[reg];
                }
            } else if reg != 31 {
                let value = c.x(reg);
                if f[2] == "cntfrq_el0" {
                    assert_eq!(value, <Cpu as Backend>::counter_frequency());
                } else {
                    assert!(
                        (before..=after).contains(&value),
                        "{row}/{before}/{value}/{after}"
                    );
                }
                state.registers[reg] = value;
            }
        } else {
            assert!(
                matches!(out,SliceOutcome::Fault(trames_engine::CpuFault::Instruction{pc:0x1004,instruction})if instruction==word)
            );
            state.pc += 4;
            assert_eq!(c.fault_retired(), 1);
        }
        assert_eq!(c.architectural_state(), state, "{row}");
        assert_eq!(e.stats.fallback_instructions, 0);
    }
}
#[test]
fn unrecognized_system_words_fault_without_entering_the_interpreter_and_keep_page_authority() {
    if !NATIVE_COMPILED {
        return;
    }
    let admitted: BTreeSet<_> = CATEGORY
        .lines()
        .map(|row| u32::from_str_radix(row.split_whitespace().next().unwrap(), 16).unwrap())
        .collect();
    let mut rejected: BTreeSet<u32> = (0..(1u32 << 24))
        .step_by(8191)
        .map(|low| 0xd5000000 | low)
        .collect();
    for &word in admitted.iter().step_by(11) {
        for bit in 0..24 {
            rejected.insert(word ^ (1 << bit));
        }
    }
    rejected.extend([
        0xd5000000, 0xd5034fdf, 0xd53b4500, 0xd51b4500, 0xd5381000, 0xd5181000, 0xd5080000,
        0xd5280000, 0xd5480000, 0xd5680000,
    ]);
    rejected.retain(|word| !admitted.contains(word));
    for (i, word) in rejected.iter().copied().enumerate() {
        let mut m = Traced {
            memory: memory(&[word, 0xd4000001]),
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
            if attempt != 0 {
                assert_eq!((m.fetches.get(), e.compilation_stats().blocks), before);
            }
        }
        if i % 97 == 0 {
            m.limit.set(u64::MAX);
            install(&mut m.memory, &[0xd503213f, 0xd4000001]);
            assert!(matches!(
                c.run_slice(&mut e, &mut m, 64),
                SliceOutcome::Syscall { instructions: 2 }
            ));
            c.set_pc(0x1000);
            install(&mut m.memory, &[word]);
            assert!(matches!(
                c.run_slice(&mut e, &mut m, 64),
                SliceOutcome::Fault(trames_engine::CpuFault::Instruction { pc: 0x1000, .. })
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
    }
    eprintln!(
        "System cold/warm/page-invalidation rejected words: {}",
        rejected.len()
    );
}
#[test]
fn rejected_system_words_retire_dirty_prefixes_and_hints_preserve_original_reservations() {
    if !NATIVE_COMPILED {
        return;
    }
    for word in [
        0xd5000000, 0xd5034fdf, 0xd53b4500, 0xd51b4500, 0xd5381000, 0xd5181000, 0xd5080000,
        0xd5280000, 0xd5480000, 0xd5680000,
    ] {
        let mut words: Vec<_> = (0..31).map(|r| 0x91000400 | (r << 5) | r).collect();
        words.extend((0..32).map(|r| 0x4ea01c00 | (r << 16) | (r << 5) | r));
        words.extend_from_slice(&[0xb1000529, 0x1e622820, 0xf9400274, word]);
        let mut state = initial();
        state.registers[19] = 0x10000 - 1;
        for budget in [1, 3, 64] {
            for mode in [0, 1, 2] {
                let e = compare_memory_sequence_mode(&words, &state, budget, mode);
                assert_eq!(e.stats.fallback_instructions, 0);
            }
        }
    }
    for immediate in 0..128 {
        let words = [
            0xc85f7c40,
            0xd503201f | (immediate << 5),
            0xc8017c40,
            0xd4000001,
        ];
        let mut state = initial();
        state.registers[2] = 0x10000;
        for budget in [1, 64] {
            for mode in [0, 1, 2] {
                let e = super::exclusive_category::compare_exclusive_sequence(
                    &words, &state, 2, 1, budget, mode,
                );
                assert_eq!(e.stats.fallback_instructions, 0);
                // Change the stored value so a reported failure must also keep
                // the old bytes. CLREX deterministically covers that outcome.
                for clear in [false, true] {
                    let mut dirty = vec![words[0], words[1], 0x91000400];
                    if clear {
                        dirty.push(0xd5033f5f);
                    }
                    let before_store = dirty.len() as u64;
                    dirty.extend_from_slice(&words[2..]);
                    let e = super::exclusive_category::compare_exclusive_sequence(
                        &dirty,
                        &state,
                        before_store,
                        1,
                        budget,
                        mode,
                    );
                    assert_eq!(e.stats.fallback_instructions, 0);
                }
            }
        }
    }
}

#[test]
fn hints_keep_the_original_guest_reservation_token_across_slice_boundaries() {
    for immediate in 0..128 {
        for mode in [0, 1, 2] {
            let word = 0xd503201f | (immediate << 5);
            let mut m = memory(&[0xc85f7c40, word, 0xd4000001]);
            m.map(0x10000, hardware_span(), Permissions::RW).unwrap();
            m.write_array(0x10000, 17u64.to_le_bytes()).unwrap();
            let mut registry = trames_memory::parallel::Registry::default();
            let mut view = (mode != 0).then(|| m.parallel_view(&mut registry).unwrap());
            if mode == 2 {
                // SAFETY: this test owns the only view and its private pages.
                assert!(unsafe {
                    trames_memory::parallel::View::try_private_epoch(&mut [view.as_mut().unwrap()])
                });
            }
            let mut cpu = Cpu::new(0x1000, 0x2ff0);
            cpu.set_x(2, 0x10000);
            let mut engine = crate::instrumented_engine();
            let loaded = if let Some(view) = &mut view {
                cpu.run_slice(&mut engine, view, 1)
            } else {
                cpu.run_slice(&mut engine, &mut m, 1)
            };
            assert!(matches!(loaded, SliceOutcome::Yield { instructions: 1 }));
            let mut before = cpu.interpreter().clone();
            let token = before.take_exclusive(0x10000, 8).unwrap();
            let mut expected = cpu.architectural_state();
            expected.pc += 4;
            let hinted = if let Some(view) = &mut view {
                cpu.run_slice(&mut engine, view, 1)
            } else {
                cpu.run_slice(&mut engine, &mut m, 1)
            };
            assert!(matches!(hinted, SliceOutcome::Yield { instructions: 1 }));
            let mut after = cpu.interpreter().clone();
            assert_eq!(
                after.take_exclusive(0x10000, 8),
                Some(token),
                "{word:x}/{mode}"
            );
            assert_eq!(cpu.architectural_state(), expected, "{word:x}/{mode}");
            if NATIVE_COMPILED {
                assert_eq!(engine.stats.fallback_instructions, 0);
            }
        }
    }
}
