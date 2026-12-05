// SPDX-License-Identifier: GPL-3.0-or-later
//! Full architectural state has already been flushed by the trampoline; the
//! interpreter's existing reservation and feature/native-call state stay live.
use super::*;
pub fn step(
    cpu: &mut Cpu,
    engine: &mut super::super::Engine,
    memory: &mut impl CpuMemory,
    retired: &mut u64,
) -> Option<SliceOutcome> {
    #[cfg(feature = "profile-fallbacks")]
    if let Ok(word) = memory.fetch_u32(cpu.inner.pc) {
        *engine.fallbacks.entry((cpu.inner.pc, word)).or_default() += 1;
    }
    match cpu.inner.step(memory) {
        Ok(trames_interpreter::Event::Continue) => {
            *retired += 1;
            if engine.statistics {
                engine.stats.fallback_instructions += 1;
            }
            None
        }
        Ok(trames_interpreter::Event::Syscall) => Some(SliceOutcome::Syscall {
            instructions: *retired + 1,
        }),
        Ok(trames_interpreter::Event::NativeCall {
            pc,
            module,
            function,
        }) => Some(SliceOutcome::NativeCall {
            instructions: *retired,
            pc,
            module,
            function,
        }),
        Ok(trames_interpreter::Event::Yield) => Some(SliceOutcome::Yield {
            instructions: *retired,
        }),
        Err(error) => {
            cpu.fault_retired = *retired;
            Some(SliceOutcome::Fault(error))
        }
    }
}
