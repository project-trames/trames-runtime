// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use trames_memory::MemoryError;
struct Word(u32);
impl CpuMemory for Word {
    fn mapped_at_or_after(&self, _: u64) -> bool {
        false
    }
    fn read(&self, a: u64, _: &mut [u8]) -> Result<(), MemoryError> {
        Err(MemoryError::Unmapped(a))
    }
    fn write(&mut self, a: u64, _: &[u8]) -> Result<(), MemoryError> {
        Err(MemoryError::Unmapped(a))
    }
    fn check(&self, a: u64, _: usize, _: trames_memory::Access) -> Result<(), MemoryError> {
        Err(MemoryError::Unmapped(a))
    }
    fn check_translation(&self, a: u64) -> Result<(), MemoryError> {
        Err(MemoryError::Unmapped(a))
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
    fn atomic_update<T>(
        &mut self,
        a: u64,
        _: usize,
        _: impl FnOnce(&mut [u8]) -> (T, bool),
    ) -> Result<T, MemoryError> {
        Err(MemoryError::Unmapped(a))
    }
    fn exclusive_read(&mut self, a: u64, _: &mut [u8]) -> Result<u128, MemoryError> {
        Err(MemoryError::Unmapped(a))
    }
    fn exclusive_write(&mut self, a: u64, _: &[u8], _: Option<u128>) -> Result<bool, MemoryError> {
        Err(MemoryError::Unmapped(a))
    }
}
fn audit_load_store_words<const FULL: bool>() {
    use std::io::Write;
    let mut admitted = std::env::var_os("TRAMES_JIT_MEMORY_ADMITTED")
        .map(|p| std::io::BufWriter::new(std::fs::File::create(p).unwrap()));
    let mut rejected = std::env::var_os("TRAMES_JIT_MEMORY_REJECTED")
        .map(|p| std::io::BufWriter::new(std::fs::File::create(p).unwrap()));
    let mut missing = std::env::var_os("TRAMES_JIT_MEMORY_MISSING")
        .map(|p| std::io::BufWriter::new(std::fs::File::create(p).unwrap()));
    let host = trames_execution::Features {
        hwcap: u64::MAX,
        hwcap2: u64::MAX,
    };
    let mut cpu = Cpu::new(0x1000, 0x10000);
    let mut state = cpu.architectural_state();
    state.registers = [0x10000; 31];
    state.nzcv = 0;
    state.fpsr = 0x10;
    state.vectors = [u128::MAX / 3; 32];
    if FULL {
        assert!(
            admitted.is_none() && rejected.is_none() && missing.is_none(),
            "full scan retains compact counts only"
        );
    }
    let mut counts = [0u64; 4];
    let mut examples = Vec::new();
    for high in 0..512 {
        if !trames_interpreter::load_store::owns_encoding(high << 23) {
            continue;
        }
        if FULL && high % 32 == 0 {
            eprintln!("Full load/store audit high={high}, counts={counts:?}");
        }
        for middle in 0..8192 {
            for low in if FULL { 0..1024 } else { 32..33 } {
                let word = (high << 23) | (middle << 10) | low;
                if !crate::features::permits(host, word) {
                    counts[3] += 1;
                    continue;
                }
                if crate::memory_ops::Operation::decode(word, 0x1000, host).is_some()
                    || mops::Operation::decode(word).is_some()
                {
                    counts[0] += 1;
                    if let Some(out) = &mut admitted {
                        writeln!(out, "{word:08x}").unwrap();
                    }
                    continue;
                }
                cpu.restore_architectural_state(&state);
                let out = cpu.step(&mut Word(word));
                if matches!(out,Err(CpuFault::Instruction{pc:0x1000,instruction})if instruction==word)
                {
                    counts[1] += 1;
                    assert_eq!(
                        cpu.architectural_state(),
                        state,
                        "rejected word changed state {word:x}"
                    );
                    if counts[1] % 64 == 0 {
                        if let Some(out) = &mut rejected {
                            writeln!(out, "{word:08x}").unwrap();
                        }
                    }
                } else {
                    counts[2] += 1;
                    if let Some(output) = &mut missing {
                        writeln!(output, "{word:08x} {out:?}").unwrap();
                    }
                    if examples.len() < 40 {
                        examples.push((word, format!("{out:?}")));
                    }
                }
            }
        }
    }
    eprintln!("Load/store primary selectors admitted/fault/missing/gated: {counts:?}; examples {examples:x?}");
    assert_eq!(
        counts.iter().sum::<u64>(),
        if FULL { 1 << 30 } else { 1 << 20 }
    );
    assert_eq!(counts[2], 0);
}

#[test]
fn load_store_primary_selectors_have_native_or_original_fault_classification() {
    audit_load_store_words::<false>();
}
#[test]
#[ignore = "complete 1,073,741,824-word audit; run explicitly in release"]
fn complete_load_store_words_have_native_or_original_fault_classification() {
    audit_load_store_words::<true>();
}

struct Pattern {
    word: u32,
    writes: Vec<(u64, Vec<u8>)>,
}
fn bytes_at(address: u64, out: &mut [u8]) {
    for (i, b) in out.iter_mut().enumerate() {
        *b = address
            .wrapping_add(i as u64)
            .wrapping_mul(17)
            .rotate_right(3) as u8;
    }
}
impl CpuMemory for Pattern {
    fn mapped_at_or_after(&self, _: u64) -> bool {
        true
    }
    fn read(&self, a: u64, out: &mut [u8]) -> Result<(), MemoryError> {
        bytes_at(a, out);
        Ok(())
    }
    fn write(&mut self, a: u64, data: &[u8]) -> Result<(), MemoryError> {
        self.writes.push((a, data.to_vec()));
        Ok(())
    }
    fn check(&self, _: u64, _: usize, _: trames_memory::Access) -> Result<(), MemoryError> {
        Ok(())
    }
    fn check_translation(&self, _: u64) -> Result<(), MemoryError> {
        Ok(())
    }
    fn fetch_u32(&self, _: u64) -> Result<u32, MemoryError> {
        Ok(self.word)
    }
    fn instruction_identity(&self) -> Identity {
        (17, 0, self.word as u64)
    }
    fn instruction_page_identity(&self, _: u64) -> Result<Identity, MemoryError> {
        Ok(self.instruction_identity())
    }
    fn atomic_update<T>(
        &mut self,
        a: u64,
        len: usize,
        f: impl FnOnce(&mut [u8]) -> (T, bool),
    ) -> Result<T, MemoryError> {
        let mut data = [0u8; 16];
        bytes_at(a, &mut data[..len]);
        let (out, written) = f(&mut data[..len]);
        if written {
            self.write(a, &data[..len])?;
        }
        Ok(out)
    }
    fn exclusive_read(&mut self, a: u64, out: &mut [u8]) -> Result<u128, MemoryError> {
        self.read(a, out)?;
        Ok(123)
    }
    fn exclusive_write(
        &mut self,
        a: u64,
        data: &[u8],
        token: Option<u128>,
    ) -> Result<bool, MemoryError> {
        if token == Some(123) {
            self.write(a, data)?;
            Ok(true)
        } else {
            Ok(false)
        }
    }
}
#[test]
fn every_admitted_load_store_selector_executes_native_fragments_with_exact_state_and_memory_effects(
) {
    use trames_engine::{Cpu as _, SliceOutcome};
    let all = trames_execution::Features {
        hwcap: u64::MAX,
        hwcap2: u64::MAX,
    };
    let mut engine = crate::Engine::default();
    let mut state = Cpu::new(0x1000, 0x10000).architectural_state();
    state.registers = [0x10000; 31];
    state.nzcv = 0;
    state.fpsr = 0x10;
    state.vectors = [u128::MAX / 3; 32];
    let mut counts = [0u64; 3];
    for high in 0..512 {
        if !trames_interpreter::load_store::owns_encoding(high << 23) {
            continue;
        }
        for middle in 0..8192 {
            let word = (high << 23) | (middle << 10) | (1 << 5);
            if !crate::features::permits(all, word)
                || crate::memory_ops::Operation::decode(word, 0x1000, all).is_none()
            {
                continue;
            }
            let mut a = Pattern {
                word,
                writes: Vec::new(),
            };
            let mut b = Pattern {
                word,
                writes: Vec::new(),
            };
            let mut native = crate::Cpu::new(0, 0);
            let mut reference = Cpu::new(0, 0);
            native.restore_architectural_state(&state);
            reference.restore_architectural_state(&state);
            let x = native.run_slice(&mut engine, &mut a, 1);
            if crate::features::permits(crate::features::profile().allowed, word) {
                let y = reference.run_slice(&mut b, 1);
                assert_eq!(format!("{x:?}"), format!("{y:?}"), "{word:x}");
                assert_eq!(
                    native.architectural_state(),
                    reference.architectural_state(),
                    "{word:x}"
                );
                assert_eq!(
                    native.fault_retired(),
                    reference.fault_retired(),
                    "{word:x}"
                );
                assert_eq!(a.writes, b.writes, "memory effects {word:x}");
                counts[usize::from(matches!(x, SliceOutcome::Fault(_)))] += 1;
            } else {
                assert!(
                    matches!(x,SliceOutcome::Fault(CpuFault::Instruction{pc:0x1000,instruction})if instruction==word),
                    "{word:x}/{x:?}"
                );
                assert_eq!(native.architectural_state(), state);
                assert!(a.writes.is_empty());
                counts[2] += 1;
            }
            assert_eq!(
                native.decode_stats().instructions,
                0,
                "reference interpreter entry {word:x}"
            );
        }
    }
    assert_eq!(engine.stats.fallback_instructions, 0);
    eprintln!(
        "All load/store execution selectors successful/alignment-fault/absent-host: {counts:?}"
    );
}

#[cfg(target_os = "linux")]
extern "C" fn expected_sigill(signal: libc::c_int) {
    unsafe {
        libc::_exit(if signal == libc::SIGILL { 77 } else { 78 });
    }
}
#[cfg(target_os = "linux")]
#[test]
#[ignore = "complete reserved-word hardware acceptance; run explicitly in release"]
fn reserved_load_store_corrections_are_sigill_on_actual_hardware() {
    let mut count = 0;
    for row in include_str!(
        "../../../docs/validation/jit-memory-encoding-20261128/reference-corrections.words"
    )
    .lines()
    {
        let (raw, reason) = row.split_once(' ').unwrap();
        if reason != "reserved" {
            continue;
        }
        let word = u32::from_str_radix(raw, 16).unwrap();
        let code = Code::publish(&[word, 0xd65f03c0]).unwrap();
        let child = unsafe { libc::fork() };
        assert!(child >= 0);
        if child == 0 {
            unsafe {
                // Child-local handler avoids the system crash-report pipeline.
                // After fork only signal/setrlimit, fixed RX code and _exit run;
                // no Rust allocation or inherited-lock operation occurs.
                if libc::signal(
                    libc::SIGILL,
                    expected_sigill as *const () as libc::sighandler_t,
                ) == libc::SIG_ERR
                {
                    libc::_exit(79);
                }
                let limit = libc::rlimit {
                    rlim_cur: 0,
                    rlim_max: 0,
                };
                libc::setrlimit(libc::RLIMIT_CORE, &limit);
                code.call_memory(std::ptr::null_mut(), 0);
                libc::_exit(0);
            }
        }
        let mut status = 0;
        assert_eq!(unsafe { libc::waitpid(child, &mut status, 0) }, child);
        assert!(
            libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 77,
            "reserved {word:x}, wait status {status:x}"
        );
        count += 1;
    }
    assert_eq!(count, 5632);
    eprintln!("Actual ARM64 reserved load/store SIGILL words: {count}");
}

#[test]
fn direct_decode_fault_preserves_the_exact_existing_reservation_token() {
    use trames_engine::{Cpu as _, SliceOutcome};
    for word in [0x08000000, 0x0c00f020, 0x68400820, 0xf8800420, 0x2d400020] {
        for budget in [1, 64] {
            let mut memory = Pattern {
                word: 0xc85f7c40,
                writes: Vec::new(),
            };
            let mut native = crate::Cpu::new(0x1000, 0x2000);
            native.inner.set_x(2, 0x10000);
            let mut engine = crate::Engine::default();
            assert!(matches!(
                native.run_slice(&mut engine, &mut memory, 1),
                SliceOutcome::Yield { instructions: 1 }
            ));
            let token = native.inner.take_exclusive(0x10000, 8);
            assert_eq!(token, Some(123));
            native.inner.set_exclusive(0x10000, 8, token.unwrap());
            let state = native.architectural_state();
            memory.word = word;
            assert!(
                matches!(native.run_slice(&mut engine,&mut memory,budget),SliceOutcome::Fault(CpuFault::Instruction{pc:0x1004,instruction})if instruction==word)
            );
            assert_eq!(native.architectural_state(), state);
            assert_eq!(native.fault_retired(), 0);
            assert_eq!(native.inner.take_exclusive(0x10000, 8), token);
            assert!(memory.writes.is_empty());
            assert_eq!(native.decode_stats().instructions, 0);
            assert_eq!(engine.stats.fallback_instructions, 0);
        }
    }
}
