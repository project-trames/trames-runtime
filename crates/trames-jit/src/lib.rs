// SPDX-License-Identifier: GPL-3.0-or-later
//! Optional software CPU backend. Native code is compiled only with an explicit
//! feature on supported hosts; products using only the interpreter never link it.
use trames_engine::{Cpu as Backend, DecodeStats, SliceOutcome};
use trames_execution::{Aarch64State, Features, Registers};
use trames_memory::{parallel::View, CpuMemory, Memory};

#[cfg(all(
    feature = "native-aarch64",
    target_arch = "aarch64",
    any(target_os = "linux", target_os = "android")
))]
mod features;
#[cfg(all(
    feature = "native-aarch64",
    target_arch = "aarch64",
    any(target_os = "linux", target_os = "android")
))]
mod memory_ops;
#[cfg(all(
    feature = "native-aarch64",
    target_arch = "aarch64",
    any(target_os = "linux", target_os = "android")
))]
mod native;
#[cfg(all(
    feature = "native-aarch64",
    target_arch = "aarch64",
    any(target_os = "linux", target_os = "android")
))]
mod system_ops;
#[cfg(all(
    feature = "native-aarch64",
    target_arch = "aarch64",
    any(target_os = "linux", target_os = "android")
))]
mod vector_ops;

/// Actual process-host capabilities; absent when native JIT is not compiled.
pub fn host_features() -> Option<Features> {
    #[cfg(all(
        feature = "native-aarch64",
        target_arch = "aarch64",
        any(target_os = "linux", target_os = "android")
    ))]
    {
        Some(features::profile().raw)
    }
    #[cfg(not(all(
        feature = "native-aarch64",
        target_arch = "aarch64",
        any(target_os = "linux", target_os = "android")
    )))]
    {
        None
    }
}

pub const NATIVE_COMPILED: bool = cfg!(all(
    feature = "native-aarch64",
    target_arch = "aarch64",
    any(target_os = "linux", target_os = "android")
));

/// Worker-private translated block bound. Interpreter-only builds allocate no
/// executable cache; consumers can use this constant for cold resource tests.
pub const NATIVE_CACHE_CAPACITY: usize = if NATIVE_COMPILED { 32768 } else { 0 };

#[derive(Clone, Debug, Default)]
pub struct Cpu {
    inner: trames_interpreter::Cpu,
    fault_retired: u64,
    execution: Option<trames_engine::ExecutionOptions>,
}
#[derive(Default)]
pub struct Engine {
    #[cfg(not(all(
        feature = "native-aarch64",
        target_arch = "aarch64",
        any(target_os = "linux", target_os = "android")
    )))]
    interpreter: trames_interpreter::Engine,
    #[cfg(all(
        feature = "native-aarch64",
        target_arch = "aarch64",
        any(target_os = "linux", target_os = "android")
    ))]
    native: native::Cache,
    pub stats: Stats,
}
#[derive(Clone, Copy, Default, Debug)]
pub struct Stats {
    pub native_blocks: u64,
    pub native_instructions: u64,
    pub fallback_instructions: u64,
    /// SVC exits compiled directly, without interpreter entry or a host SVC.
    pub direct_syscall_exits: u64,
}
/// Cold compiler totals, never updated by individual executed instructions.
#[derive(Clone, Copy, Default, Debug)]
pub struct CompilationStats {
    pub blocks: u64,
    pub host_words: u64,
    pub register_loads: u64,
    pub register_stores: u64,
    /// Native sites that can reuse a previously checked unchanged guest address.
    pub address_reuses: u64,
    pub regions: u64,
    pub region_blocks: u64,
    pub region_instructions: u64,
    pub memory_groups: u64,
    pub index_spans: u64,
}
/// Execution/link counters; per-instruction guest memory accesses are unchanged.
#[derive(Clone, Copy, Default, Debug)]
pub struct LinkStats {
    pub entries: u64,
    pub linked_blocks: u64,
    pub syscall_resumes: u64,
    pub lookups: u64,
}
/// Diagnostics for native memory fragments and their compatible execution chains.
#[derive(Clone, Copy, Debug, Default)]
pub struct MemoryStats {
    /// Closed private LL/SC windows executed without a Rust helper between them.
    pub exclusive_windows: u64,
    pub instructions: u64,
    pub staged: u64,
    /// C entries through the shared memory-capable frame (including scalar links).
    pub fused_entries: u64,
    /// All blocks in those chains; no extra hot counter distinguishes scalar links.
    pub fused_blocks: u64,
    /// Inline scalar/paired/ordered access through a bounded direct page loan.
    pub hardware: u64,
    /// Hardware accesses using a protected bias or register-held span/address.
    pub direct: u64,
}
impl Engine {
    /// Changes generated code only at the cold configuration boundary.
    pub fn set_statistics(&mut self, enabled: bool) {
        #[cfg(all(
            feature = "native-aarch64",
            target_arch = "aarch64",
            any(target_os = "linux", target_os = "android")
        ))]
        self.native.set_statistics(enabled);
        #[cfg(not(all(
            feature = "native-aarch64",
            target_arch = "aarch64",
            any(target_os = "linux", target_os = "android")
        )))]
        let _ = enabled;
    }
    pub fn statistics_enabled(&self) -> bool {
        #[cfg(all(
            feature = "native-aarch64",
            target_arch = "aarch64",
            any(target_os = "linux", target_os = "android")
        ))]
        {
            self.native.statistics()
        }
        #[cfg(not(all(
            feature = "native-aarch64",
            target_arch = "aarch64",
            any(target_os = "linux", target_os = "android")
        )))]
        {
            false
        }
    }
    pub fn memory_stats(&self) -> MemoryStats {
        #[cfg(all(
            feature = "native-aarch64",
            target_arch = "aarch64",
            any(target_os = "linux", target_os = "android")
        ))]
        {
            self.native.memory_stats()
        }
        #[cfg(not(all(
            feature = "native-aarch64",
            target_arch = "aarch64",
            any(target_os = "linux", target_os = "android")
        )))]
        {
            MemoryStats::default()
        }
    }
    pub fn link_stats(&self) -> LinkStats {
        #[cfg(all(
            feature = "native-aarch64",
            target_arch = "aarch64",
            any(target_os = "linux", target_os = "android")
        ))]
        {
            if self.native.statistics() {
                self.native.links_stats
            } else {
                Default::default()
            }
        }
        #[cfg(not(all(
            feature = "native-aarch64",
            target_arch = "aarch64",
            any(target_os = "linux", target_os = "android")
        )))]
        {
            LinkStats::default()
        }
    }

    pub fn compilation_stats(&self) -> CompilationStats {
        #[cfg(all(
            feature = "native-aarch64",
            target_arch = "aarch64",
            any(target_os = "linux", target_os = "android")
        ))]
        {
            self.native.compilation_stats()
        }
        #[cfg(not(all(
            feature = "native-aarch64",
            target_arch = "aarch64",
            any(target_os = "linux", target_os = "android")
        )))]
        {
            CompilationStats::default()
        }
    }
}
impl Cpu {
    pub fn interpreter(&self) -> &trames_interpreter::Cpu {
        &self.inner
    }
    pub fn run_slice(
        &mut self,
        engine: &mut Engine,
        memory: &mut impl CpuMemory,
        budget: u64,
    ) -> SliceOutcome {
        self.fault_retired = 0;
        // Same slice borrow as the interpreter; no new global/resource lock.
        self.run_borrowed::<true, false>(engine, &mut *memory.cpu_slice(), budget)
    }
    /// Approximate production scheduling for embeddings with an existing memory
    /// borrow. Debuggers and hard instruction limits use run_slice instead.
    pub fn run_cooperative_slice(
        &mut self,
        engine: &mut Engine,
        memory: &mut impl CpuMemory,
        budget: u64,
    ) -> SliceOutcome {
        self.fault_retired = 0;
        self.run_borrowed::<true, true>(engine, &mut *memory.cpu_slice(), budget)
    }
    fn run_borrowed<const RETRY: bool, const COOPERATIVE: bool>(
        &mut self,
        engine: &mut Engine,
        memory: &mut impl CpuMemory,
        budget: u64,
    ) -> SliceOutcome {
        self.run_borrowed_native::<RETRY, COOPERATIVE, _, _>(
            engine,
            memory,
            budget,
            &mut trames_engine::DeferredNative,
        )
    }
    fn run_borrowed_native<
        const RETRY: bool,
        const COOPERATIVE: bool,
        M: CpuMemory,
        H: trames_engine::NativeHandler<M>,
    >(
        &mut self,
        engine: &mut Engine,
        memory: &mut M,
        budget: u64,
        handler: &mut H,
    ) -> SliceOutcome {
        #[cfg(all(
            feature = "native-aarch64",
            target_arch = "aarch64",
            any(target_os = "linux", target_os = "android")
        ))]
        let _native_session = {
            if let Some(options) = self.execution {
                engine.native.set_options(options);
            }
            engine.native.borrowed_session()
        };
        #[cfg(all(
            feature = "native-aarch64",
            target_arch = "aarch64",
            any(target_os = "linux", target_os = "android")
        ))]
        let budget = if COOPERATIVE && budget != 0 {
            budget.max(native::BLOCK_LIMIT)
        } else {
            budget
        };
        let mut retired = 0;
        #[cfg(all(
            feature = "native-aarch64",
            target_arch = "aarch64",
            any(target_os = "linux", target_os = "android")
        ))]
        let mut native_calls = 0;
        #[cfg(not(all(
            feature = "native-aarch64",
            target_arch = "aarch64",
            any(target_os = "linux", target_os = "android")
        )))]
        let _ = handler;
        while retired < budget {
            #[cfg(all(
                feature = "native-aarch64",
                target_arch = "aarch64",
                any(target_os = "linux", target_os = "android")
            ))]
            {
                if let Some(instructions) =
                    engine
                        .native
                        .syscall(&mut self.inner, memory, budget - retired)
                {
                    engine.stats.native_blocks += 1;
                    engine.stats.native_instructions += instructions - 1;
                    engine.stats.direct_syscall_exits += 1;
                    return SliceOutcome::Syscall {
                        instructions: retired + instructions,
                    };
                }
            }
            #[cfg(all(
                feature = "native-aarch64",
                target_arch = "aarch64",
                any(target_os = "linux", target_os = "android")
            ))]
            match if COOPERATIVE {
                engine
                    .native
                    .execute_cooperative(&mut self.inner, memory, budget - retired)
            } else {
                engine
                    .native
                    .execute(&mut self.inner, memory, budget - retired)
            } {
                Ok(exit) => {
                    retired += exit.instructions;
                    engine.stats.native_blocks += exit.blocks;
                    // SVC is a translated control exit, separate from native
                    // guest ALU/branch instructions and fallback execution.
                    engine.stats.native_instructions +=
                        exit.instructions - u64::from(exit.exit == native::Exit::Syscall);
                    match exit.exit {
                        native::Exit::Continue => {}
                        native::Exit::Yield => {
                            return SliceOutcome::Yield {
                                instructions: retired,
                            }
                        }
                        native::Exit::Retry => {
                            // No instruction ran. Reborrow current epochs and
                            // let the original identity/page cache revalidate.
                            // The retry limit is monomorphized: no hot local
                            // counter/flag, and at most one cold extra entry.
                            if RETRY {
                                return self.retry_invalidated::<COOPERATIVE>(
                                    engine, memory, budget, retired,
                                );
                            }
                            return SliceOutcome::Yield {
                                instructions: retired,
                            };
                        }
                        native::Exit::NativeCall => {
                            let call = trames_engine::NativeCall {
                                pc: self.inner.pc,
                                module: self.inner.x(16),
                                function: self.inner.x(17),
                                args: [self.inner.x(0), self.inner.x(1), self.inner.x(2)],
                            };
                            if !self.execution.unwrap_or_default().native_stub_fusion
                                || !handler.enabled()
                            {
                                return SliceOutcome::NativeCall {
                                    instructions: retired,
                                    pc: call.pc,
                                    module: call.module,
                                    function: call.function,
                                };
                            }
                            if !handler.read_only(call) {
                                engine.native.invalidate_operands();
                            }
                            self.inner.clear_exclusive();
                            let Some(value) = handler.invoke(memory, call) else {
                                return SliceOutcome::NativeCall {
                                    instructions: retired,
                                    pc: call.pc,
                                    module: call.module,
                                    function: call.function,
                                };
                            };
                            self.inner.set_x(0, value.value);
                            self.inner.set_x(1, u64::from(value.fallback));
                            self.inner.pc = call.pc.wrapping_add(4);
                            retired += 1;
                            if !value.fallback
                                && self
                                    .inner
                                    .native_return(memory, budget.saturating_sub(retired))
                            {
                                retired += 1;
                            }
                            native_calls += 1;
                            if native_calls == 32 {
                                return SliceOutcome::Yield {
                                    instructions: retired,
                                };
                            }
                        }
                        native::Exit::Syscall => {
                            engine.stats.direct_syscall_exits += 1;
                            return SliceOutcome::Syscall {
                                instructions: retired,
                            };
                        }
                    }
                    continue;
                }
                Err(error) => {
                    let (instructions, blocks) = engine.native.take_fault_progress();
                    self.fault_retired = retired + instructions;
                    engine.stats.native_instructions += instructions;
                    engine.stats.native_blocks += blocks;
                    return SliceOutcome::Fault(error);
                }
            }
            #[cfg(not(all(
                feature = "native-aarch64",
                target_arch = "aarch64",
                any(target_os = "linux", target_os = "android")
            )))]
            {
                // Compile-time interpreter-only backend. Native builds have no
                // interpreter engine field and no instruction-stepping call here.
                let outcome = self
                    .inner
                    .run_with_engine(&mut engine.interpreter, memory, 1);
                match outcome {
                    SliceOutcome::Yield { instructions } => {
                        retired += instructions;
                        engine.stats.fallback_instructions += instructions;
                        if instructions == 0 {
                            return SliceOutcome::Yield {
                                instructions: retired,
                            };
                        }
                    }
                    SliceOutcome::Syscall { instructions } => {
                        engine.stats.fallback_instructions += instructions;
                        return SliceOutcome::Syscall {
                            instructions: retired + instructions,
                        };
                    }
                    SliceOutcome::NativeCall {
                        instructions,
                        pc,
                        module,
                        function,
                    } => {
                        return SliceOutcome::NativeCall {
                            instructions: retired + instructions,
                            pc,
                            module,
                            function,
                        };
                    }
                    SliceOutcome::Fault(error) => {
                        self.fault_retired = retired + self.inner.fault_retired();
                        return SliceOutcome::Fault(error);
                    }
                }
            }
        }
        SliceOutcome::Yield {
            instructions: retired,
        }
    }
    #[cfg(all(
        feature = "native-aarch64",
        target_arch = "aarch64",
        any(target_os = "linux", target_os = "android")
    ))]
    #[cold]
    #[inline(never)]
    fn retry_invalidated<const COOPERATIVE: bool>(
        &mut self,
        engine: &mut Engine,
        memory: &mut impl CpuMemory,
        budget: u64,
        retired: u64,
    ) -> SliceOutcome {
        // All epoch/data/FP loans ended with the previous native return. Keep
        // the original slice custody and CPU banks; do not copy task state or
        // request another slice borrow. Continued invalidation yields its slot.
        match self.run_borrowed::<false, COOPERATIVE>(engine, memory, budget - retired) {
            SliceOutcome::Yield { instructions } => SliceOutcome::Yield {
                instructions: retired + instructions,
            },
            SliceOutcome::Syscall { instructions } => SliceOutcome::Syscall {
                instructions: retired + instructions,
            },
            SliceOutcome::NativeCall {
                instructions,
                pc,
                module,
                function,
            } => SliceOutcome::NativeCall {
                instructions: retired + instructions,
                pc,
                module,
                function,
            },
            SliceOutcome::Fault(error) => {
                self.fault_retired += retired;
                SliceOutcome::Fault(error)
            }
        }
    }
}
impl Registers for Cpu {
    fn x(&self, index: usize) -> u64 {
        self.inner.x(index)
    }
    fn set_x(&mut self, index: usize, value: u64) {
        self.inner.set_x(index, value);
    }
    fn pc(&self) -> u64 {
        self.inner.pc
    }
}
impl Backend for Cpu {
    type Engine = Engine;
    const FEATURES: Features = Features {
        hwcap: 3,
        hwcap2: 0,
    };
    const FEATURE_NAMES: &'static str = "fp asimd";
    fn features() -> Features {
        #[cfg(all(
            feature = "native-aarch64",
            target_arch = "aarch64",
            any(target_os = "linux", target_os = "android")
        ))]
        {
            features::profile().allowed
        }
        #[cfg(not(all(
            feature = "native-aarch64",
            target_arch = "aarch64",
            any(target_os = "linux", target_os = "android")
        )))]
        {
            <trames_interpreter::Cpu as Backend>::features()
        }
    }
    fn feature_names() -> &'static str {
        #[cfg(all(
            feature = "native-aarch64",
            target_arch = "aarch64",
            any(target_os = "linux", target_os = "android")
        ))]
        {
            &features::profile().names
        }
        #[cfg(not(all(
            feature = "native-aarch64",
            target_arch = "aarch64",
            any(target_os = "linux", target_os = "android")
        )))]
        {
            <trames_interpreter::Cpu as Backend>::feature_names()
        }
    }
    fn clock_sample() -> Option<trames_engine::ClockSample> {
        trames_interpreter::counter::sample()
    }
    const EXACT_INSTRUCTIONS: bool = true;
    fn new(pc: u64, sp: u64) -> Self {
        Self {
            inner: trames_interpreter::Cpu::new(pc, sp),
            fault_retired: 0,
            execution: None,
        }
    }
    fn counter_frequency() -> u64 {
        <trames_interpreter::Cpu as Backend>::counter_frequency()
    }
    fn sp(&self) -> u64 {
        self.inner.sp()
    }
    fn set_sp(&mut self, value: u64) {
        self.inner.set_sp(value);
    }
    fn set_pc(&mut self, value: u64) {
        self.inner.pc = value;
    }
    fn set_tls(&mut self, value: u64) {
        self.inner.tpidr_el0 = value;
    }
    fn architectural_state(&self) -> Aarch64State {
        self.inner.architectural_state()
    }
    fn restore_architectural_state(&mut self, state: &Aarch64State) {
        self.inner.restore_architectural_state(state);
    }
    fn inline_native_calls(&self) -> bool {
        self.inner.inline_native_calls()
    }
    fn shared_raw_memory(&self) -> bool {
        self.execution.unwrap_or_default().shared_memory
    }
    fn native_return(&mut self, memory: &mut View, credit: u64) -> bool {
        self.inner.native_return(memory, credit)
    }
    fn set_execution_options(&mut self, options: trames_engine::ExecutionOptions) {
        #[cfg(all(
            feature = "native-aarch64",
            target_arch = "aarch64",
            any(target_os = "linux", target_os = "android")
        ))]
        let options = trames_engine::ExecutionOptions {
            statistics: statistics_from_environment().unwrap_or(options.statistics),
            ..options
        };
        self.inner.set_execution_options(options);
        self.execution = Some(options);
    }
    fn inherit_exec(&mut self, parent: &Self) {
        self.execution = parent.execution;
        self.inner.inherit_exec(&parent.inner);
    }
    fn set_native_calls(&mut self, enabled: bool) {
        self.inner.set_native_calls(enabled);
    }
    fn set_vulkan_calls(&mut self, enabled: bool) {
        self.inner.set_vulkan_calls(enabled);
    }
    fn set_audio_calls(&mut self, enabled: bool) {
        self.inner.set_audio_calls(enabled);
    }
    fn set_video_calls(&mut self, enabled: bool) {
        self.inner.set_video_calls(enabled);
    }
    fn clear_exclusive(&mut self) {
        self.inner.clear_exclusive();
    }
    fn fault_retired(&self) -> u64 {
        self.fault_retired
    }
    fn decode_stats(&self) -> DecodeStats {
        self.inner.decode_stats()
    }
    fn run(&mut self, engine: &mut Engine, memory: &mut Memory, budget: u64) -> SliceOutcome {
        self.run_slice(engine, memory, budget)
    }
    fn run_parallel(
        &mut self,
        engine: &mut Engine,
        memory: &mut View,
        budget: u64,
    ) -> SliceOutcome {
        self.run_slice(engine, memory, budget)
    }
    fn run_scheduled_native<H: trames_engine::NativeHandler<View>>(
        &mut self,
        engine: &mut Engine,
        memory: &mut View,
        budget: u64,
        precise: bool,
        handler: &mut H,
    ) -> SliceOutcome {
        memory.begin_cpu();
        self.fault_retired = 0;
        #[cfg(all(
            feature = "native-aarch64",
            target_arch = "aarch64",
            any(target_os = "linux", target_os = "android")
        ))]
        {
            if !precise && self.execution.unwrap_or_default().cooperative {
                return self
                    .run_borrowed_native::<true, true, _, _>(engine, memory, budget, handler);
            }
            self.run_borrowed_native::<true, false, _, _>(engine, memory, budget, handler)
        }
        #[cfg(not(all(
            feature = "native-aarch64",
            target_arch = "aarch64",
            any(target_os = "linux", target_os = "android")
        )))]
        {
            self.inner.run_scheduled_native(
                &mut engine.interpreter,
                memory,
                budget,
                precise,
                handler,
            )
        }
    }
    fn run_scheduled(
        &mut self,
        engine: &mut Engine,
        memory: &mut View,
        budget: u64,
        precise: bool,
    ) -> SliceOutcome {
        #[cfg(all(
            feature = "native-aarch64",
            target_arch = "aarch64",
            any(target_os = "linux", target_os = "android")
        ))]
        if !precise && self.execution.unwrap_or_default().cooperative {
            self.fault_retired = 0;
            return self.run_borrowed::<true, true>(engine, &mut *memory.cpu_slice(), budget);
        }
        #[cfg(not(all(
            feature = "native-aarch64",
            target_arch = "aarch64",
            any(target_os = "linux", target_os = "android")
        )))]
        let _ = precise;
        self.run_slice(engine, memory, budget)
    }
}

#[cfg(all(
    feature = "native-aarch64",
    target_arch = "aarch64",
    any(target_os = "linux", target_os = "android")
))]
fn statistics_from_environment() -> Option<bool> {
    match std::env::var("TRAMES_JIT_STATS").ok()?.as_str() {
        "1" | "true" => Some(true),
        "0" | "false" => Some(false),
        _ => None,
    }
}

#[cfg(all(
    test,
    feature = "native-aarch64",
    target_arch = "aarch64",
    any(target_os = "linux", target_os = "android")
))]
#[path = "../../trames-engine/test-support/native_continuation.rs"]
mod native_continuation_tests;
#[cfg(all(
    test,
    feature = "native-aarch64",
    target_arch = "aarch64",
    any(target_os = "linux", target_os = "android")
))]
#[test]
fn native_continuation_preserves_loans_and_exact_short_credits() {
    native_continuation_tests::check::<Cpu>();
}
