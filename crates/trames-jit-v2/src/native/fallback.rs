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
    checked(cpu, engine, memory, retired, None)
}

pub fn prefix(
    cpu: &mut Cpu,
    engine: &mut super::super::Engine,
    memory: &mut impl CpuMemory,
    retired: &mut u64,
    stop: &Stop,
) -> Option<SliceOutcome> {
    checked(cpu, engine, memory, retired, Some(stop))
}

fn checked(
    cpu: &mut Cpu,
    engine: &mut super::super::Engine,
    memory: &mut impl CpuMemory,
    retired: &mut u64,
    stop: Option<&Stop>,
) -> Option<SliceOutcome> {
    #[cfg(feature = "profile-fallbacks")]
    if stop.is_none() {
        if let Ok(word) = memory.fetch_u32(cpu.inner.pc) {
            *engine.fallbacks.entry((cpu.inner.pc, word)).or_default() += 1;
        }
    }
    // The live registry also observes file writes and stores by other CPUs.
    // Only our own checked code store must interrupt this mm's native peers.
    // Explicit IC maintenance already does that through the original mm.
    let local = memory.fastmem_view().map(|view| view.fastmem_code_stores());
    let before = local.is_none().then(|| memory.instruction_identity());
    let generation = engine.native.cache.epoch();
    let result = if let Some(stop) = stop {
        let (preceding, last) = cpu
            .inner
            .step_prefix(memory, || stop.flag.load(Ordering::Acquire) != 0);
        *retired += preceding;
        if engine.statistics {
            engine.stats.fallback_instructions += preceding;
        }
        last
    } else {
        cpu.inner.step(memory)
    };
    let changed = match before {
        Some(old) => old != memory.instruction_identity(),
        None => local != memory.fastmem_view().map(|view| view.fastmem_code_stores()),
    };
    if changed && engine.native.cache.epoch() == generation {
        if let Some(vm) = engine
            .native
            .shared
            .as_ref()
            .and_then(|binding| binding.vm.upgrade())
        {
            vm.invalidate();
        }
    }
    match result {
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
