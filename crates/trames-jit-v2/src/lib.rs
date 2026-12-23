// SPDX-License-Identifier: GPL-3.0-or-later
#![recursion_limit = "512"]
//! Android AArch64 JIT v2. Precise execution always uses the reference engine.
//! Executable mappings and assembly are absent on Apple and non-AArch64 hosts.
use std::sync::{
    atomic::{AtomicU32, Ordering},
    Arc,
};
use trames_engine::{Cpu as Backend, CpuFault, DecodeStats, ExecutionInterrupt, SliceOutcome};
use trames_execution::{Aarch64State, Features, Registers};
use trames_memory::{parallel::View, CpuMemory, Memory};

#[cfg(all(
    feature = "native-aarch64",
    target_arch = "aarch64",
    any(target_os = "linux", target_os = "android")
))]
mod native;

/// Automatic guest placement for the initial Android 39-bit host profile.
pub const VA_LIMIT: u64 = 1 << 34;

pub const NATIVE_COMPILED: bool = cfg!(all(
    feature = "native-aarch64",
    target_arch = "aarch64",
    any(target_os = "linux", target_os = "android")
));

#[derive(Clone, Debug, Default)]
pub struct Cpu {
    inner: trames_interpreter::Cpu,
    single_step: bool,
    fault_retired: u64,
}

#[derive(Default)]
pub struct Engine {
    interpreter: trames_interpreter::Engine,
    interrupt: Option<Arc<Stop>>,
    deadline: Option<std::time::Instant>,
    statistics: bool,
    #[cfg(feature = "profile-fallbacks")]
    fallbacks: std::collections::HashMap<(u64, u32), u64>,
    #[cfg(feature = "profile-fallbacks")]
    faults: std::collections::HashMap<(u64, u64, u32, bool), u64>,
    #[cfg(feature = "profile-fallbacks")]
    projection_failures: std::collections::HashMap<(u64, u64, bool, u8), u64>,
    pub stats: Stats,
    #[cfg(all(
        feature = "native-aarch64",
        target_arch = "aarch64",
        any(target_os = "linux", target_os = "android")
    ))]
    native: native::Engine,
}

/// Cold-boundary counters. No generated instruction updates a statistic.
#[derive(Clone, Copy, Debug, Default)]
pub struct Stats {
    pub native_entries: u64,
    pub native_instructions: u64,
    pub fallback_instructions: u64,
    pub fastmem_faults: u64,
    pub fastmem_projections: u64,
    pub fastmem_projection_failures: u64,
    pub ibtc_hits: u64,
    pub cache_lookups: u64,
}
impl Engine {
    pub fn set_statistics(&mut self, enabled: bool) {
        self.statistics = enabled;
    }
}

#[derive(Default)]
#[repr(C)]
struct Stop {
    #[cfg(all(
        feature = "native-aarch64",
        target_arch = "aarch64",
        any(target_os = "linux", target_os = "android")
    ))]
    context: std::cell::UnsafeCell<native::abi::Context>,
    flag: AtomicU32,
}
// Only the execution owner accesses context. Other token owners touch flag
// alone, which is a separate atomic field after the context allocation.
unsafe impl Send for Stop {}
unsafe impl Sync for Stop {}
impl ExecutionInterrupt for Stop {
    fn request_exit(&self) {
        self.flag.store(1, Ordering::Release);
    }
}

impl Cpu {
    /// Non-precise development entry for Memory and custom CpuMemory providers.
    /// Native blocks may finish beyond credit; use Cpu::run for exact limits.
    pub fn run_cooperative(
        &mut self,
        engine: &mut Engine,
        memory: &mut impl CpuMemory,
        budget: u64,
    ) -> SliceOutcome {
        self.fault_retired = 0;
        if self.single_step || !NATIVE_COMPILED {
            return self.exact(
                engine,
                memory,
                if self.single_step {
                    budget.min(1)
                } else {
                    budget
                },
            );
        }
        #[cfg(all(
            feature = "native-aarch64",
            target_arch = "aarch64",
            any(target_os = "linux", target_os = "android")
        ))]
        {
            let mut memory = memory.cpu_slice();
            native::run(self, engine, &mut *memory, budget)
        }
        #[cfg(not(all(
            feature = "native-aarch64",
            target_arch = "aarch64",
            any(target_os = "linux", target_os = "android")
        )))]
        unreachable!()
    }

    fn exact(
        &mut self,
        engine: &mut Engine,
        memory: &mut impl CpuMemory,
        budget: u64,
    ) -> SliceOutcome {
        let result = self
            .inner
            .run_with_engine(&mut engine.interpreter, memory, budget);
        self.fault_retired = self.inner.fault_retired();
        result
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
    type Access = View;
    type Engine = Engine;
    type Options = trames_engine::ExecutionOptions;
    // Constants retain the reference ceiling; native runtime hooks use host caps.
    const FEATURES: Features = <trames_interpreter::Cpu as Backend>::FEATURES;
    const FEATURE_NAMES: &'static str = <trames_interpreter::Cpu as Backend>::FEATURE_NAMES;
    const VA_LIMIT: u64 = if NATIVE_COMPILED {
        VA_LIMIT
    } else {
        trames_memory::ADDRESS_LIMIT
    };
    const EXACT_INSTRUCTIONS: bool = false;
    #[cfg(all(
        feature = "native-aarch64",
        target_arch = "aarch64",
        any(target_os = "linux", target_os = "android")
    ))]
    fn features() -> Features {
        native::features::profile().allowed
    }
    #[cfg(all(
        feature = "native-aarch64",
        target_arch = "aarch64",
        any(target_os = "linux", target_os = "android")
    ))]
    fn feature_names() -> &'static str {
        &native::features::profile().names
    }

    fn image_memory(limit: usize) -> Memory {
        // Direct precise execution can still run through the interpreter.
        Memory::new(limit)
    }
    fn memory_context() -> trames_memory::parallel::Registry {
        let mut context = trames_memory::parallel::Registry::default();
        if NATIVE_COMPILED {
            context.use_fastmem();
        }
        context
    }
    fn initialize_mm(memory: &mut Memory) -> Result<(), trames_memory::MemoryError> {
        #[cfg(all(
            feature = "native-aarch64",
            target_arch = "aarch64",
            any(target_os = "linux", target_os = "android")
        ))]
        if memory.execution_state::<native::shared::Vm>().is_none() {
            let identity = memory.instruction_identity().0;
            memory.get_or_init_execution_state(|| Ok(native::shared::acquire(identity)))?;
        }
        let _ = memory;
        Ok(())
    }
    fn bind_access(view: &mut View) {
        if NATIVE_COMPILED {
            view.enable_fastmem();
        }
    }
    fn clock_sample() -> Option<trames_engine::ClockSample> {
        trames_interpreter::counter::sample()
    }
    fn counter_frequency() -> u64 {
        <trames_interpreter::Cpu as Backend>::counter_frequency()
    }
    fn new(pc: u64, sp: u64) -> Self {
        Self {
            inner: trames_interpreter::Cpu::new(pc, sp),
            ..Self::default()
        }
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
    fn set_native_calls(&mut self, enabled: bool) {
        self.inner.set_native_calls(enabled);
    }
    fn set_vulkan_calls(&mut self, enabled: bool) {
        self.inner.set_vulkan_calls(enabled);
    }
    fn set_video_calls(&mut self, enabled: bool) {
        self.inner.set_video_calls(enabled);
    }
    fn set_audio_calls(&mut self, enabled: bool) {
        self.inner.set_audio_calls(enabled);
    }
    fn set_single_step(&mut self, enabled: bool) {
        self.single_step = enabled;
    }
    fn execution_options(&self) -> trames_engine::ExecutionOptions {
        self.inner.execution_options()
    }
    fn set_execution_options(&mut self, options: trames_engine::ExecutionOptions) {
        self.inner.set_execution_options(options);
    }
    fn inherit_exec(&mut self, parent: &Self) {
        self.inner.inherit_exec(&parent.inner);
    }
    fn shared_raw_memory(&self) -> bool {
        NATIVE_COMPILED || self.inner.shared_raw_memory()
    }
    fn take_hardware_wait(engine: &mut Engine) -> Option<Arc<trames_memory::HardwareWait>> {
        #[cfg(all(
            feature = "native-aarch64",
            target_arch = "aarch64",
            any(target_os = "linux", target_os = "android")
        ))]
        {
            engine.native.take_wait()
        }
        #[cfg(not(all(
            feature = "native-aarch64",
            target_arch = "aarch64",
            any(target_os = "linux", target_os = "android")
        )))]
        {
            let _ = engine;
            None
        }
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
    fn execution_interrupt(
        engine: &mut Engine,
    ) -> Result<Option<Arc<dyn ExecutionInterrupt>>, CpuFault> {
        Ok(Some(
            engine
                .interrupt
                .get_or_insert_with(Default::default)
                .clone(),
        ))
    }
    fn begin_execution(
        engine: &mut Engine,
    ) -> Result<Option<Arc<dyn ExecutionInterrupt>>, CpuFault> {
        // A fresh assignment gets a new token. Retained old handles cannot stop
        // a later task on this worker, and no request is lost at native entry.
        engine.interrupt = Some(Arc::default());
        Self::execution_interrupt(engine)
    }
    fn finish_execution(engine: &mut Engine) {
        #[cfg(all(
            feature = "native-aarch64",
            target_arch = "aarch64",
            any(target_os = "linux", target_os = "android")
        ))]
        engine.native.finish();
        engine.interrupt = None;
        engine.deadline = None;
    }
    fn set_execution_deadline(engine: &mut Engine, deadline: Option<std::time::Instant>) {
        engine.deadline = deadline;
    }
    fn run(&mut self, engine: &mut Engine, memory: &mut Memory, budget: u64) -> SliceOutcome {
        self.exact(
            engine,
            memory,
            if self.single_step {
                budget.min(1)
            } else {
                budget
            },
        )
    }
    fn run_scheduled(
        &mut self,
        engine: &mut Engine,
        memory: &mut View,
        instructions: Option<u64>,
        precise: bool,
    ) -> SliceOutcome {
        if precise || self.single_step {
            // Debugging and perf need a bounded return from the precise
            // engine even in an unlimited session. Never charge this as a
            // session instruction limit.
            const OBSERVATION_POLL: u64 = 65_536;
            let budget = instructions.unwrap_or(OBSERVATION_POLL);
            self.exact(
                engine,
                memory,
                if self.single_step {
                    budget.min(1)
                } else {
                    budget
                },
            )
        } else {
            self.run_cooperative(engine, memory, u64::MAX)
        }
    }
}

#[cfg(feature = "profile-fallbacks")]
impl Drop for Engine {
    fn drop(&mut self) {
        eprintln!("JIT2_STATS {:?}", self.stats);
        let mut faults: Vec<_> = self.faults.iter().collect();
        faults.sort_unstable_by_key(|(_, count)| std::cmp::Reverse(**count));
        for (&(pc, page, word, write), &count) in faults.into_iter().take(64) {
            eprintln!("JIT2_FASTMEM {pc:x} {page:x} {word:08x} {write} {count}");
        }
        let mut rejected: Vec<_> = self.projection_failures.iter().collect();
        rejected.sort_unstable_by_key(|(_, count)| std::cmp::Reverse(**count));
        for (&(pc, page, write, flags), &count) in rejected.into_iter().take(64) {
            eprintln!("JIT2_PROJECT_REJECT {pc:x} {page:x} {write} {flags:02x} {count}");
        }
        for (&(pc, word), &count) in &self.fallbacks {
            eprintln!("JIT2_FALLBACK {pc:x} {word:08x} {count}");
        }
    }
}
