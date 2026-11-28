// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use trames_memory::MemoryError;
struct Word(u32);
impl CpuMemory for Word {
    fn mapped_at_or_after(&self, _: u64) -> bool {
        false
    }
    fn read(&self, _: u64, _: &mut [u8]) -> Result<(), MemoryError> {
        panic!("system data read")
    }
    fn write(&mut self, _: u64, _: &[u8]) -> Result<(), MemoryError> {
        panic!("system data write")
    }
    fn check(&self, _: u64, _: usize, _: trames_memory::Access) -> Result<(), MemoryError> {
        panic!("system permission query")
    }
    fn check_translation(&self, _: u64) -> Result<(), MemoryError> {
        panic!("system translation")
    }
    fn fetch_u32(&self, _: u64) -> Result<u32, MemoryError> {
        Ok(self.0)
    }
    fn instruction_identity(&self) -> Identity {
        (0, 0, self.0 as u64)
    }
    fn instruction_page_identity(&self, _: u64) -> Result<Identity, MemoryError> {
        Ok(self.instruction_identity())
    }
    fn cpu_hardware_ordering(&self) -> bool {
        true
    }
    fn atomic_update<T>(
        &mut self,
        _: u64,
        _: usize,
        _: impl FnOnce(&mut [u8]) -> (T, bool),
    ) -> Result<T, MemoryError> {
        panic!("system transaction")
    }
    fn exclusive_read(&mut self, _: u64, _: &mut [u8]) -> Result<u128, MemoryError> {
        panic!("system exclusive read")
    }
    fn exclusive_write(&mut self, _: u64, _: &[u8], _: Option<u128>) -> Result<bool, MemoryError> {
        panic!("system exclusive write")
    }
}

/// The prior native ownership plus every already translated direct branch.
/// This exists only in acceptance, never as an executed guest preflight.
fn remaining(word: u32) -> bool {
    !scalar::owns(word)
        && !crate::vector_ops::owns(word)
        && !trames_interpreter::load_store::owns_encoding(word)
        && !trames_interpreter::system::owns_encoding(word)
        && !trames_interpreter::control::owns_encoding(word)
        && word & 0x7c000000 != 0x14000000
        && word & 0x7e000000 != 0x34000000
        && word & 0x7e000000 != 0x36000000
}
fn audit<const FULL: bool>() {
    let mut cpu = Cpu::new(0x1000, 0x2000);
    let mut state = cpu.architectural_state();
    state.registers = std::array::from_fn(|i| (i as u64).wrapping_mul(0x123456789abcdef));
    state.vectors = std::array::from_fn(|i| (u128::MAX / 33).wrapping_mul(i as u128 + 1));
    state.nzcv = 0xb0000000;
    state.fpsr = 0x10;
    state.tpidr_el0 = 123;
    state.tpidr2_el0 = 456;
    cpu.restore_architectural_state(&state);
    let mut count = 0u64;
    for high in 0..512 {
        if !remaining(high << 23) {
            continue;
        }
        for middle in 0..8192 {
            for low in if FULL { 0..1024 } else { 32..33 } {
                let word = (high << 23) | (middle << 10) | low;
                assert!(remaining(word));
                let out = cpu.step(&mut Word(word));
                assert!(
                    matches!(out,Err(CpuFault::Instruction{pc:0x1000,instruction})if instruction==word),
                    "{word:x}/{out:?}"
                );
                assert_eq!(cpu.architectural_state(), state, "{word:x}");
                count += 1;
                if !FULL && count % 4093 == 0 {
                    let out = cpu.run_slice(&mut Word(word), 1);
                    assert!(
                        matches!(out,trames_engine::SliceOutcome::Fault(CpuFault::Instruction{pc:0x1000,instruction})if instruction==word)
                    );
                    assert_eq!(cpu.architectural_state(), state);
                }
            }
        }
    }
    assert_eq!(count, if FULL { 1191182336 } else { 1163264 });
    eprintln!(
        "Remaining reserved/scalable/control words: {count} exact unchanged-state reference faults"
    );
}
#[test]
fn all_remaining_selectors_are_original_reference_instruction_faults() {
    audit::<false>();
}
#[test]
#[ignore = "complete remaining 1,191,182,336-word reference audit; run optimized explicitly"]
fn complete_remaining_words_are_original_reference_instruction_faults() {
    audit::<true>();
}

#[test]
fn native_engine_excludes_interpreter_resources_and_errors_retain_original_tokens() {
    use trames_engine::{Cpu as _, SliceOutcome};
    let engine = crate::Engine {
        native: Cache::default(),
        stats: Default::default(),
    };
    assert_eq!(
        std::mem::size_of_val(&engine),
        std::mem::size_of::<Cache>() + std::mem::size_of::<crate::Stats>()
    );
    eprintln!(
        "Native Engine/Cache/Stats: {}/{}/{}",
        std::mem::size_of_val(&engine),
        std::mem::size_of::<Cache>(),
        std::mem::size_of::<crate::Stats>()
    );
    for word in [0u32, 0x04000000, 0x80800000, 0x55000000, 0xf7ffffff] {
        let mut c = crate::Cpu::new(0x1000, 0x2000);
        c.inner.set_exclusive(0x10000, 8, 123);
        let state = c.architectural_state();
        let mut e = crate::Engine::default();
        assert!(
            matches!(c.run_slice(&mut e,&mut Word(word),1),SliceOutcome::Fault(CpuFault::Instruction{pc:0x1000,instruction})if instruction==word)
        );
        assert_eq!(c.architectural_state(), state);
        assert_eq!(c.inner.take_exclusive(0x10000, 8), Some(123));
        assert_eq!(c.decode_stats().instructions, 0);
    }
}
