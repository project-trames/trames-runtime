// SPDX-License-Identifier: GPL-3.0-or-later
//! Movable amd64 task state; all host handles remain on the original worker.
use trames_engine::{CpuFault, DecodeStats, SliceOutcome};
use trames_execution::{
    X86_64Abi, X86_64Features, X86_64RegisterFile, X86_64Registers, X86_64UserState,
};
use trames_memory::{
    parallel::{Registry, View},
    Memory, MemoryError,
};
type Fault = CpuFault<X86_64Abi>;
type Outcome = SliceOutcome<X86_64Abi>;
#[derive(Clone, Default)]
pub struct Cpu {
    pub state: X86_64UserState,
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    media_calls: trames_x86_64::native::MediaCalls,
}
impl X86_64RegisterFile for Cpu {
    #[inline(always)]
    fn general_registers(&self) -> &X86_64Registers {
        &self.state.regs
    }
    #[inline(always)]
    fn general_registers_mut(&mut self) -> &mut X86_64Registers {
        &mut self.state.regs
    }
    #[inline(always)]
    fn original_syscall(&self) -> u64 {
        self.state.orig_rax
    }
    #[inline(always)]
    fn set_original_syscall(&mut self, number: u64) {
        self.state.orig_rax = number;
    }
}
#[derive(Default)]
pub struct Engine {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    executor: Option<super::engine::Executor>,
    registry: Registry,
}
impl Engine {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    fn prepare(&mut self) -> Result<&mut super::engine::Executor, Fault> {
        if self.executor.is_none() {
            self.executor =
                Some(super::engine::Executor::new().map_err(|e| Fault::Host(e.to_string()))?);
        }
        Ok(self.executor.as_mut().unwrap())
    }
    pub fn mapped_bytes(&self) -> usize {
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        {
            self.executor.as_ref().map_or(0, |e| e.mapped_bytes())
        }
        #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
        {
            0
        }
    }
    pub fn ram_slots(&self) -> usize {
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        {
            self.executor.as_ref().map_or(0, |e| e.slot_count())
        }
        #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
        {
            0
        }
    }
}
impl Cpu {
    fn parallel(
        &mut self,
        engine: &mut Engine,
        memory: &mut View,
        quantum: std::time::Duration,
    ) -> Outcome {
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        {
            match engine.prepare() {
                Ok(executor) => {
                    executor.run_with_media(&mut self.state, memory, quantum, self.media_calls)
                }
                Err(error) => Outcome::Fault(error),
            }
        }
        #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
        {
            let _ = (engine, memory, quantum);
            Outcome::Fault(Fault::Host("amd64 KVM requires Linux/amd64".into()))
        }
    }
    fn coordinated(
        &mut self,
        engine: &mut Engine,
        memory: &mut Memory,
        registry: &mut Registry,
        quantum: std::time::Duration,
    ) -> Outcome {
        if let Err(error) =
            <Self as trames_engine::Cpu<X86_64Abi>>::prepare_hardware_memory(memory, registry)
        {
            return Outcome::Fault(Fault::Memory {
                pc: self.state.regs.rip,
                error,
            });
        }
        let Some(mut view) = memory.parallel_view(registry) else {
            return Outcome::Fault(Fault::Host("Runtime rejected amd64 hardware memory".into()));
        };
        view.enable_hardware();
        let outcome = self.parallel(engine, &mut view, quantum);
        drop(view);
        if let Err(error) = memory.commit_parallel() {
            return Outcome::Fault(Fault::Memory {
                pc: self.state.regs.rip,
                error,
            });
        }
        outcome
    }
}
impl trames_engine::Cpu<X86_64Abi> for Cpu {
    type Engine = Engine;
    type Options = ();
    const NATIVE_POINTER_IMPORTS: bool = false;
    const FEATURES: X86_64Features = X86_64Features;
    const FEATURE_NAMES: &'static str = "fpu tsc msr pae cx8 cmov mmx fxsr sse sse2 syscall nx lm";
    const EXACT_INSTRUCTIONS: bool = false;
    fn new(pc: u64, sp: u64) -> Self {
        Self {
            state: X86_64UserState::for_exec(pc, sp),
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            media_calls: Default::default(),
        }
    }
    fn sp(&self) -> u64 {
        self.state.regs.rsp
    }
    fn set_sp(&mut self, value: u64) {
        self.state.regs.rsp = value;
    }
    fn set_pc(&mut self, value: u64) {
        self.state.regs.rip = value;
    }
    fn set_tls(&mut self, value: u64) {
        self.state.fs_base = value;
        self.state.fs_selector = 0;
    }
    fn architectural_state(&self) -> X86_64UserState {
        self.state.clone()
    }
    fn restore_architectural_state(&mut self, state: &X86_64UserState) {
        self.state.clone_from(state);
    }
    fn set_native_calls(&mut self, enabled: bool) {
        assert!(!enabled, "KVM executes original amd64 instructions");
    }
    fn set_vulkan_calls(&mut self, enabled: bool) {
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        self.media_calls.set(trames_x86_64::native::VULKAN, enabled);
        #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
        let _ = enabled;
    }
    fn set_audio_calls(&mut self, enabled: bool) {
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        self.media_calls.set(trames_x86_64::native::AUDIO, enabled);
        #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
        let _ = enabled;
    }
    fn set_video_calls(&mut self, enabled: bool) {
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        self.media_calls.set(trames_x86_64::native::VIDEO, enabled);
        #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
        let _ = enabled;
    }
    fn set_single_step(&mut self, enabled: bool) {
        self.state.regs.rflags =
            (self.state.regs.rflags & !0x100) | if enabled { 0x100 } else { 0 };
    }
    fn clear_exclusive(&mut self) {}
    fn fault_retired(&self) -> u64 {
        0
    }
    fn decode_stats(&self) -> DecodeStats {
        DecodeStats::default()
    }
    fn execution_interrupt(
        engine: &mut Engine,
    ) -> Result<Option<std::sync::Arc<dyn trames_engine::ExecutionInterrupt>>, Fault> {
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        {
            Ok(Some(engine.prepare()?.interrupt()))
        }
        #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
        {
            let _ = engine;
            Err(Fault::Host("amd64 KVM requires Linux/amd64".into()))
        }
    }
    fn begin_execution(
        engine: &mut Engine,
    ) -> Result<Option<std::sync::Arc<dyn trames_engine::ExecutionInterrupt>>, Fault> {
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        {
            let executor = engine.prepare()?;
            executor
                .begin_assignment()
                .map_err(|e| Fault::Host(e.to_string()))?;
            Ok(Some(executor.interrupt()))
        }
        #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
        {
            Self::execution_interrupt(engine)
        }
    }
    fn finish_execution(engine: &mut Engine) {
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        if let Some(executor) = &mut engine.executor {
            executor.finish_assignment();
        }
        #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
        let _ = engine;
    }
    fn set_execution_deadline(engine: &mut Engine, deadline: Option<std::time::Instant>) {
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        if let Ok(executor) = engine.prepare() {
            executor.set_deadline(deadline);
        }
        #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
        let _ = (engine, deadline);
    }
    fn prepare_hardware_memory(
        memory: &mut Memory,
        registry: &mut Registry,
    ) -> Result<(), MemoryError> {
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        {
            super::space::SharedSpace::prepare(memory, registry)
        }
        #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
        {
            registry.use_hardware();
            memory.prepare_hardware()
        }
    }
    fn prepare_hardware_view(view: &mut View) {
        view.enable_hardware();
    }
    fn take_hardware_wait(
        engine: &mut Engine,
    ) -> Option<std::sync::Arc<trames_memory::HardwareWait>> {
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        {
            engine.executor.as_mut().and_then(|e| e.take_wait())
        }
        #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
        {
            let _ = engine;
            None
        }
    }
    fn run(&mut self, engine: &mut Engine, memory: &mut Memory, _: u64) -> Outcome {
        let mut registry = std::mem::take(&mut engine.registry);
        let result = self.coordinated(
            engine,
            memory,
            &mut registry,
            std::time::Duration::from_millis(2),
        );
        engine.registry = registry;
        result
    }
    const QUIESCED: Option<trames_engine::Quiesced<Self, X86_64Abi>> = Some(Self::coordinated);
    fn run_scheduled(
        &mut self,
        engine: &mut Engine,
        memory: &mut View,
        _: Option<u64>,
        _: bool,
    ) -> Outcome {
        self.parallel(engine, memory, std::time::Duration::from_millis(2))
    }
}

#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
mod tests;

#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
#[path = "../../../trames-engine/test-support/hardware_remap.rs"]
mod hardware_remap;
