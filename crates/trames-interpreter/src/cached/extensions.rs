// SPDX-License-Identifier: GPL-3.0-or-later
//! Cold admission of common CPU-only and ordered/vector operations.
use super::*;

pub(super) fn instruction(word: u32, op: Op, wide: bool) -> Instruction {
    Instruction {
        word,
        rd: Register::decode(word),
        rn: Register::decode(word >> 5),
        rm: Register::decode(word >> 16),
        wide,
        op,
    }
    .resolved_slots()
}
pub(super) fn decode(word: u32) -> Instruction {
    let mut ins = Instruction::decode(word);
    if !matches!(ins.op, Op::FallbackWrite) {
        return ins;
    }
    let system = match word & !31 {
        0xd53bd040 => Some(0),
        0xd53bd0a0 => Some(1),
        0xd53bd060 => Some(2),
        0xd53be000 => Some(3),
        0xd53be040 | 0xd53be020 | 0xd53be0c0 | 0xd53be0a0 => Some(4),
        0xd53b4200 => Some(5),
        0xd53b4400 => Some(6),
        0xd53b4420 => Some(7),
        0xd53b0020 => Some(8),
        0xd53b00e0 => Some(9),
        _ => None,
    };
    if let Some(kind) = system {
        ins.op = Op::SystemRead(kind);
        return ins;
    }
    if word & 0x7fe0e000 == 0x1ac04000 {
        let bytes = 1u8 << ((word >> 10) & 3);
        if (word >> 31 != 0) == (bytes == 8) {
            ins.op = Op::Crc {
                bytes,
                castagnoli: word & (1 << 12) != 0,
            };
        }
        return ins;
    }
    if let Some(memory) = memory_extensions::decode(word) {
        return memory;
    }
    if let Some(fp) = floating::decode(word) {
        return fp;
    }
    if let Some(vector) = simd::decode(word) {
        return vector;
    }
    // Implemented RAM writers are in the canonical load/store primary groups
    // or DC ZVA. Read-only cache operations/barriers still end unstable loans,
    // but do not pay a possible-self-modification identity check.
    if !super::super::load_store::owns_encoding(word) && word & !31 != 0xd50b7420 {
        let memory = word == 0xd50330ff
            || matches!(word & 0xfffff0ff, 0xd503309f | 0xd50330bf | 0xd50330df)
            || matches!(
                word & !31,
                0xd50b7b20 | 0xd50b7a20 | 0xd50b7e20 | 0xd50b7520
            );
        let code_sync = word & 0xfffff0ff == 0xd50330df || word & !31 == 0xd50b7520;
        ins.op = Op::FallbackPure { memory, code_sync };
    }
    ins
}
#[inline(always)]
pub(super) fn system_value<const SLOW: bool>(
    cpu: &mut Cpu,
    flags: &ConditionFlags,
    kind: u8,
) -> u64 {
    match kind {
        0 => cpu.tpidr_el0,
        1 => cpu.tpidr2_el0,
        2 => 0,
        3 => super::super::counter::frequency(),
        4 if SLOW => super::super::counter::read(),
        5 => (flags.bits() as u64) << 28,
        6 => cpu.fpcr as u64,
        7 if SLOW => {
            cpu.fpsr |= trames_compute::status();
            cpu.fpsr as u64
        }
        8 => 0xb4448004,
        9 => 4,
        // SAFETY: cold decode admits only these virtual system registers. The
        // two ordinary-call cases tail-jump to their checked CPU-only handler.
        _ => unsafe { std::hint::unreachable_unchecked() },
    }
}
#[inline]
pub(super) fn crc(bytes: u8, castagnoli: bool, checksum: u32, data: u64) -> u32 {
    if let Some(value) = trames_compute::crc(bytes as u32, castagnoli, checksum, data) {
        return value;
    }
    let polynomial = if castagnoli { 0x82f63b78 } else { 0xedb88320 };
    let mut value = checksum;
    for byte in 0..bytes {
        value ^= ((data >> (byte * 8)) & 255) as u32;
        for _ in 0..8 {
            value = (value >> 1) ^ if value & 1 != 0 { polynomial } else { 0 };
        }
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;
    use trames_memory::{Memory, Permissions};
    fn memory(words: &[u32]) -> Memory {
        let mut memory = Memory::default();
        memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        memory.map(0x2000, PAGE_SIZE, Permissions::RW).unwrap();
        for (index, word) in words.iter().enumerate() {
            memory
                .write_array(0x1000 + index as u64 * 4, word.to_le_bytes())
                .unwrap();
        }
        memory.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
        memory
    }
    #[test]
    fn virtual_system_reads_crc_and_flag_options_match_the_step_oracle() {
        let mut words = vec![];
        for reg in [
            0xd53bd040, 0xd53bd0a0, 0xd53bd060, 0xd53be000, 0xd53b4200, 0xd53b4400, 0xd53b4420,
            0xd53b0020, 0xd53b00e0,
        ] {
            for rd in [0, 31] {
                words.push(reg | rd);
            }
        }
        for power in 0..4 {
            for castagnoli in 0..2 {
                for (rd, rn, rm) in [(0, 1, 2), (31, 31, 31)] {
                    words.push(
                        0x1ac04000
                            | ((power == 3) as u32) << 31
                            | (power << 10)
                            | (castagnoli << 12)
                            | (rm << 16)
                            | (rn << 5)
                            | rd,
                    );
                }
            }
        }
        for word in words {
            let mut memory = memory(&[0xab020023, word, 0xd4000001]);
            let mut engine = crate::Engine::default();
            let mut cpu = Cpu::new(0x1000, 0);
            for enabled in [false, true, false, true] {
                cpu.pc = 0x1000;
                cpu.set_interpreter_cached_extensions(enabled);
                cpu.set_x(1, u64::MAX);
                cpu.set_x(2, 1);
                cpu.tpidr_el0 = 0x12345678;
                cpu.tpidr2_el0 = 0xabcdef;
                cpu.fpcr = 0x00800000;
                cpu.fpsr = 0x08000010;
                cpu.set_nzcv(11);
                let mut oracle = cpu.clone();
                let a = cpu.run_with_engine(&mut engine, &mut memory, 2048);
                let b = oracle.run_reference(&mut memory, 2048);
                assert_eq!(format!("{a:?}"), format!("{b:?}"));
                assert_eq!(
                    cpu.architectural_state(),
                    oracle.architectural_state(),
                    "{word:08x}/{enabled}"
                );
            }
        }
        let mut m = memory(&[0x1e621823, 0xd53b4420, 0xd4000001]); // FDIV; MRS FPSR.
        let mut cpu = Cpu::new(0x1000, 0);
        cpu.set_vector(1, 1.0f64.to_bits() as u128);
        cpu.set_vector(2, 0);
        let mut oracle = cpu.clone();
        cpu.run_slice(&mut m, 2048);
        oracle.run_reference(&mut m, 2048);
        assert_eq!(cpu.architectural_state(), oracle.architectural_state());
        assert_ne!(cpu.x(0) & 2, 0);
        for word in [0xd53be040, 0xd53be020, 0xd53be0c0, 0xd53be0a0] {
            let mut m = memory(&[word, 0xd4000001]);
            let mut cpu = Cpu::new(0x1000, 0);
            cpu.run_slice(&mut m, 2048);
            let first = cpu.x(0);
            cpu.pc = 0x1000;
            cpu.run_slice(&mut m, 2048);
            assert!(cpu.x(0) >= first);
        }
    }
    #[test]
    fn pure_fallback_sequential_branches_faults_and_credit_match_reference() {
        // RBIT, DMB, BRAAZ x1, RETAA, ISB, and an invalid opcode.
        for word in [
            0xdac00083, 0xd5033bbf, 0xd61f083f, 0xd65f0bff, 0xd5033fdf, 0,
        ] {
            for slot in [0, 1022, 1023] {
                for budget in [1, 1023, 1024, 1025, 4096] {
                    let mut words = vec![0xd503201f; 1024];
                    words[slot] = word;
                    let mut m = memory(&words);
                    let pc = 0x1000 + slot as u64 * 4;
                    let mut cpu = Cpu::new(pc, 0);
                    cpu.set_x(1, 0x1000);
                    cpu.set_x(4, 0x123456789abcdef0);
                    cpu.set_x(30, 0x1ffc);
                    cpu.set_nzcv(11);
                    let mut engine = crate::Engine::default();
                    for _ in 0..2 {
                        cpu.pc = pc;
                        let mut reference = cpu.clone();
                        let mut counter = cpu.clone();
                        let a = cpu.run_with_engine(&mut engine, &mut m, budget);
                        let b = reference.run_reference(&mut m, budget);
                        assert_eq!(
                            format!("{a:?}"),
                            format!("{b:?}"),
                            "{word:08x}/{slot}/{budget}"
                        );
                        assert_eq!(cpu.architectural_state(), reference.architectural_state());
                        if matches!(a, SliceOutcome::Fault(_)) {
                            let retired =
                                (0..budget).find(|_| counter.step(&mut m).is_err()).unwrap();
                            assert_eq!(cpu.fault_retired(), retired);
                        }
                    }
                }
            }
        }
    }
    #[test]
    fn pure_cpu_fallback_retains_data_loans_and_provider_barriers_end_unstable_ones() {
        for (middle, expected_hit) in [(0xdac00083, true), (0xd5033bbf, false)] {
            // RBIT / DMB ISH.
            let mut m = memory(&[0xc89ffc22, middle, 0xc8dffc20, 0xd4000001]);
            m.write_array(0x2000, 0u64.to_le_bytes()).unwrap();
            let mut cpu = Cpu::new(0x1000, 0);
            let mut engine = crate::Engine::default();
            for _ in 0..2 {
                cpu.pc = 0x1000;
                cpu.set_x(1, 0x2000);
                cpu.set_x(2, 7);
                cpu.run_with_engine(&mut engine, &mut m, 2048);
            }
            assert_eq!(cpu.x(0), 7);
            assert_eq!(
                engine.decoded.data.as_ref().unwrap().ordered_hits.get() != 0,
                cfg!(target_arch = "aarch64") && expected_hit
            );
        }
    }
    #[test]
    fn isb_observes_an_external_code_patch_without_per_pure_instruction_identity_queries() {
        let mut root = memory(&[
            0xf9000065, 0xc8dffc80, 0xb4ffffe0, 0xd5033fdf, 0xd2800020, 0xd4000001,
        ]);
        root.protect(
            0x1000,
            PAGE_SIZE,
            Permissions {
                read: true,
                write: true,
                execute: true,
            },
        )
        .unwrap();
        root.write_array(0x2000, 0u64.to_le_bytes()).unwrap();
        root.write_array(0x2010, 0u64.to_le_bytes()).unwrap();
        let mut reader = root.parallel_view(&mut Default::default()).unwrap();
        let mut writer = reader.clone();
        let mut cpu = Cpu::new(0x1010, 0);
        let mut engine = crate::Engine::default();
        cpu.run_with_engine(&mut engine, &mut reader, 1);
        assert_eq!(cpu.x(0), 1); // Cache old MOV.
        cpu.pc = 0x1000;
        cpu.set_x(3, 0x2000);
        cpu.set_x(4, 0x2010);
        cpu.set_x(5, 1);
        let patcher = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
            while writer.read_array::<8>(0x2000).unwrap() == 0u64.to_le_bytes() {
                assert!(std::time::Instant::now() < deadline);
                std::thread::yield_now();
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
            writer
                .write_array(0x1010, 0xd2800040u32.to_le_bytes())
                .unwrap();
            writer.fence(std::sync::atomic::Ordering::Release);
            writer.write_array(0x2010, 1u64.to_le_bytes()).unwrap();
        });
        let result = cpu.run_with_engine(&mut engine, &mut reader, 100_000_000);
        patcher.join().unwrap();
        assert!(matches!(result, SliceOutcome::Syscall { .. }));
        assert_eq!(cpu.x(0), 2);
    }
}
