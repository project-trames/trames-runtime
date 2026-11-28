// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use std::io::Write;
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
const CATEGORY: &str =
    include_str!("../../../docs/validation/jit-system-encoding-20261128/category.words");
fn admitted(word: u32) -> bool {
    scalar::decode(word).is_some()
        || crate::system_ops::register(word).is_some()
        || crate::system_ops::hint(word)
        || crate::system_ops::barrier(word)
        || matches!(
            word & !31,
            0xd50b7420 | 0xd50b7b20 | 0xd50b7a20 | 0xd50b7e20 | 0xd50b7520
        )
}
#[test]
fn every_system_word_is_admitted_or_an_original_unchanged_state_instruction_fault() {
    let mut valid = vec![false; 1 << 24];
    for row in CATEGORY.lines() {
        let word = u32::from_str_radix(row.split_whitespace().next().unwrap(), 16).unwrap();
        assert_eq!(word >> 24, 0xd5);
        valid[(word & 0xffffff) as usize] = true;
    }
    let mut cpu = Cpu::new(0x1000, 0x2000);
    let mut state = cpu.architectural_state();
    state.nzcv = 0xb0000000;
    state.fpsr = 0x10;
    state.tpidr_el0 = 123;
    state.tpidr2_el0 = 456;
    state.registers = std::array::from_fn(|r| (r as u64).wrapping_mul(0x123456789abcdef));
    state.vectors = std::array::from_fn(|r| (u128::MAX / 33).wrapping_mul(r as u128 + 1));
    cpu.restore_architectural_state(&state);
    let mut counts = [0u64; 2];
    for (low, expected) in valid.into_iter().enumerate() {
        let word = 0xd5000000 | low as u32;
        assert_eq!(admitted(word), expected, "system classification {word:x}");
        if expected {
            counts[0] += 1;
            continue;
        }
        let outcome = cpu.step(&mut Word(word));
        assert!(
            matches!(outcome,Err(CpuFault::Instruction{pc:0x1000,instruction}) if instruction==word),
            "{word:x}/{outcome:?}"
        );
        assert_eq!(
            cpu.architectural_state(),
            state,
            "system error changed state {word:x}"
        );
        counts[1] += 1;
    }
    assert_eq!(counts, [1060, (1 << 24) - 1060]);
    eprintln!(
        "Complete D5 byte: {} admitted, {} original unchanged-state faults",
        counts[0], counts[1]
    );
}
#[test]
fn admitted_system_code_keeps_native_words_and_original_layouts() {
    let mut output = std::env::var_os("TRAMES_JIT_SYSTEM_CODEGEN")
        .map(|p| std::io::BufWriter::new(std::fs::File::create(p).unwrap()));
    if let Some(out) = &mut output {
        writeln!(
            out,
            "LAYOUT {} {} {} {}",
            std::mem::size_of::<crate::memory_ops::Operation>(),
            std::mem::size_of::<Block>(),
            std::mem::size_of::<Node>(),
            std::mem::size_of::<Frame>()
        )
        .unwrap();
    }
    let mut compiled_count = 0;
    for row in CATEGORY.lines() {
        let fields: Vec<_> = row.split_whitespace().collect();
        let word = u32::from_str_radix(fields[0], 16).unwrap();
        if fields[1] == "cache" {
            continue;
        }
        for mode in [0, 8, 31] {
            let compiled = compile_with_features(
                &Word(word),
                0x1000,
                1,
                0,
                mode,
                trames_execution::Features {
                    hwcap: u64::MAX,
                    hwcap2: u64::MAX,
                },
            )
            .unwrap()
            .unwrap();
            if fields[1] == "hint" {
                let nop = compile_with_features(
                    &Word(0xd503201f),
                    0x1000,
                    1,
                    0,
                    mode,
                    trames_execution::Features {
                        hwcap: u64::MAX,
                        hwcap2: u64::MAX,
                    },
                )
                .unwrap()
                .unwrap();
                assert_eq!(
                    compiled.block.code.published_words(),
                    nop.block.code.published_words(),
                    "hint must use existing NOP body, never guest host-control words: {word:x}"
                );
            }
            if let Some(out) = &mut output {
                write!(out, "{word:08x} {mode}").unwrap();
                for w in compiled.block.code.published_words() {
                    write!(out, " {w:08x}").unwrap();
                }
                writeln!(out).unwrap();
            }
            compiled_count += 1;
        }
    }
    assert_eq!(compiled_count, 2700);
    eprintln!("System native code receipt: {compiled_count} programs");
}
