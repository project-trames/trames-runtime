// SPDX-License-Identifier: GPL-3.0-or-later
//! Cold task/executor interface. Ordinary guest instructions and accesses stay
//! inside each engine, with static dispatch and its existing memory model.
#![no_std]
#![cfg_attr(test, recursion_limit = "512")]
extern crate alloc;
use alloc::{boxed::Box, string::String};
use core::fmt;
use trames_execution::{
    Aarch64Abi, ArchitecturalException, ExecutionArchitecture, Registers, SmeConfig, SmeState,
};
use trames_memory::{Memory, MemoryError, TaskAccess};
mod native;
pub use native::{
    x86_64_media_slot, x86_64_media_trap, DeferredNative, NativeCall, NativeHandler, NativeReturn,
};

/// Who returns a running CPU to the scheduler when a slice expires.
/// A CPU with its own timer does not need a host interrupt table. A
/// uniprocessor has no remote kick but still owns its hardware timer.
#[derive(Clone, Copy)]
pub enum Preemption {
    Cooperative,
    LocalTimer { kick: Option<fn(usize)> },
    ExternalInterrupt,
}

impl Preemption {
    pub const fn for_engine(exact_instructions: bool) -> Self {
        if exact_instructions {
            Self::Cooperative
        } else {
            Self::ExternalInterrupt
        }
    }
}

/// Read-only scheduler policy at a timer or user-entry boundary. It never
/// transfers memory ownership. Check again after publishing a tickless run.
pub trait SliceControl {
    /// Can an already armed local maintenance interrupt cover an
    /// ordinary wake? Never request an extra timer for this purpose.
    fn wake_covered(&self, _due: trames_shared::time::Instant) -> bool {
        false
    }
    fn can_extend_slice(&self) -> bool;
    /// Earliest timer/protocol deadline when no idle slot can service it.
    fn maintenance_deadline(&self) -> Option<trames_shared::time::Instant>;
}

/// Enter a bounded hardware run while the mapping transaction owns this mm.
/// The caller admits the window *only* if this capability is present.
pub type Quiesced<C, A = Aarch64Abi> =
    fn(&mut C, &mut <C as Cpu<A>>::Engine, &mut Memory, core::time::Duration) -> SliceOutcome<A>;

/// Only an executor that can stay parked on its original host thread may
/// relinquish its mapping and later accept a replacement within one entry.
#[cfg(not(target_os = "none"))]
pub type Parkable<C, A = Aarch64Abi> = fn(
    &mut C,
    &mut <C as Cpu<A>>::Engine,
    &mut Option<Box<<C as Cpu<A>>::Access>>,
    &mut dyn MemoryPause<<C as Cpu<A>>::Access>,
) -> SliceOutcome<A>;

/// Mapping rendezvous on the original worker. The caller has published writes
/// and stopped its CPU; no guest byte borrow may survive this callback. A true
/// return installs the newly authorized mm. On cancellation the
/// access may be absent: the backend must fully capture CPU state and yield, and
/// the worker must not access guest memory before ordinary redispatch.
#[cfg(not(target_os = "none"))]
pub trait MemoryPause<M: TaskAccess = trames_memory::TaskMemory> {
    fn pause(&mut self, access: &mut Option<Box<M>>) -> bool;
    /// Only at the backend's existing quantum boundary. False preserves the
    /// ordinary handoff; true permits bounded same-worker user-mode renewal.
    fn can_extend_slice(&self) -> bool {
        false
    }
}

#[derive(Default, Clone, Copy, Debug)]
pub struct DecodeStats {
    pub lookups: u64,
    pub misses: u64,
    pub instructions: u64,
}

#[derive(Debug)]
pub enum CpuFault<A: ExecutionArchitecture = Aarch64Abi> {
    /// Host transport failure; never converted to a guest signal.
    Host(String),
    Memory {
        pc: u64,
        error: MemoryError,
    },
    Instruction {
        pc: u64,
        instruction: u32,
    },
    Trap {
        pc: u64,
        instruction: u32,
        signal: u32,
        code: i32,
    },
    /// Only the selected ISA's exception payload is present. ARM's payload
    /// is uninhabited, preserving its existing fault and slice return layouts.
    Exception(A::Exception),
}
impl<A: ExecutionArchitecture> CpuFault<A> {
    pub fn is_single_step(&self) -> bool {
        match self {
            Self::Trap {
                signal: 5, code: 2, ..
            } => true,
            Self::Exception(exception) => exception.is_single_step(),
            _ => false,
        }
    }
    pub fn pending_page(&self) -> Option<&trames_memory::PageFault> {
        match self {
            Self::Memory {
                error: MemoryError::Pending(fault),
                ..
            } => Some(fault),
            _ => None,
        }
    }
}
impl<A: ExecutionArchitecture> fmt::Display for CpuFault<A> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Host(error) => write!(f, "execution backend: {error}"),
            Self::Exception(exception) => fmt::Display::fmt(exception, f),
            Self::Memory { pc, error } => write!(f, "CPU fault at PC {pc:#x}: {error}"),
            Self::Trap {
                pc,
                instruction,
                signal,
                ..
            } => write!(
                f,
                "CPU exception {instruction:#010x} at PC {pc:#x} (signal {signal})"
            ),
            Self::Instruction { pc, instruction } => write!(
                f,
                "unsupported or unallocated instruction {instruction:#010x} at PC {pc:#x}"
            ),
        }
    }
}
impl<A: ExecutionArchitecture> core::error::Error for CpuFault<A> {}

#[derive(Debug)]
pub enum SliceOutcome<A: ExecutionArchitecture = Aarch64Abi> {
    Syscall {
        instructions: u64,
    },
    /// Instructions before the pending HLT; it retires only on a committed return.
    NativeCall {
        instructions: u64,
        pc: u64,
        module: u64,
        function: u64,
    },
    Yield {
        instructions: u64,
    },
    Fault(CpuFault<A>),
}

/// A backend counter in the guest architectural clock's domain (CNTVCT or TSC).
/// The hardware backend must preserve this domain across vCPU migration/sleep.
#[derive(Clone, Copy)]
pub struct ClockSample {
    pub ticks: u64,
    pub frequency: u64,
    /// Whether the counter advances while the host is suspended.
    pub includes_suspend: bool,
}

pub use trames_execution::ExecutionInterrupt;

/// Software execution choices shared by the interpreter and JIT.
#[cfg(not(target_os = "none"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExecutionOptions {
    pub statistics: bool,
    pub interpreter_data_tlb: bool,
    pub interpreter_cooperative: bool,
    pub interpreter_cached_extensions: bool,
    pub interpreter_fusion: bool,
    pub native_stub_fusion: bool,
}
#[cfg(not(target_os = "none"))]
impl Default for ExecutionOptions {
    fn default() -> Self {
        Self {
            statistics: false,
            interpreter_data_tlb: true,
            interpreter_cooperative: true,
            interpreter_cached_extensions: true,
            interpreter_fusion: true,
            native_stub_fusion: true,
        }
    }
}

/// Movable task state is separate from the host-thread-affine execution engine.
/// Engines are created on the thread that executes them and never sent to a
/// worker. Interpreter states retain their decoder and deferred flags in place.
/// The architecture is a compile-time parameter, defaulting to the existing
/// AArch64 API. Hardware implementations select the matching host ISA with cfg;
/// this interface does not introduce cross-ISA guest execution.
/// ```compile_fail
/// use trames_engine::Cpu;
/// use trames_execution::{Aarch64State, X86_64Abi};
/// fn restore<C: Cpu<X86_64Abi>>(cpu: &mut C) {
///     cpu.restore_architectural_state(&Aarch64State::default());
/// }
/// ```
pub trait Cpu<A: ExecutionArchitecture = Aarch64Abi>: Default + Clone + Send + 'static {
    type Engine: Default;
    /// Fixed at build time. Hardware takes the original address space and
    /// never instantiates the software translation or alias registry.
    type Access: TaskAccess;
    fn memory_context() -> <Self::Access as TaskAccess>::Context {
        Default::default()
    }
    /// Cold settings inherited by independent images. Hardware has no
    /// software execution settings and uses the zero-sized unit type.
    type Options: Copy + Default + Send + Sync;
    /// Stable resident slots can deliver an mm interrupt directly. The
    /// worker's existing pending bit is authoritative, including requests
    /// before CPU entry. Hosted engines bind per-assignment handles instead.
    const MAPPING_IPI: Option<fn(usize)> = None;
    const PREEMPTION: Preemption = Preemption::for_engine(Self::EXACT_INSTRUCTIONS);
    fn bind_worker_pending(
        _engine: &mut Self::Engine,
        _pending: &alloc::sync::Arc<core::sync::atomic::AtomicBool>,
    ) {
    }
    /// Whether execution can alias retained native allocations without a file
    /// descriptor. Backends needing a second revocable file alias opt out at
    /// compile time; this never adds an ordinary memory-access check.
    const NATIVE_POINTER_IMPORTS: bool = true;
    /// The amd64 vDSO can read the current Runtime slot through selector 0x4b.
    const VDSO_GETCPU_LSL: bool = false;
    /// Maximum host sampling window accepted for this backend's clock source.
    const CLOCK_SAMPLE_MAX_DURATION: core::time::Duration = core::time::Duration::from_micros(1);
    /// The backend invalidates registered clock pages before host suspend and
    /// rebases them on resume. clock_sample must be unavailable while suspended.
    const CLOCK_SUSPEND_OBSERVED: bool = false;
    fn observe_clock(_: alloc::sync::Arc<dyn trames_shared::monotonic::ClockObserver>) {}
    /// Optional coherent counter for the common Linux monotonic clock vDSO.
    /// Without a counter the vDSO delegates clock reads to Linux syscalls.
    fn clock_sample() -> Option<ClockSample> {
        None
    }

    /// Frequency of the guest architectural delay timer, for ARM64 cpuinfo.
    fn counter_frequency() -> u64 {
        Self::clock_sample().map_or(0, |sample| sample.frequency)
    }

    /// Prepare the thread-affine engine on its worker before the first CPU
    /// entry of an assignment. Software engines use their existing local poll.
    fn execution_interrupt(
        _: &mut Self::Engine,
    ) -> Result<Option<alloc::sync::Arc<dyn ExecutionInterrupt>>, CpuFault<A>> {
        Ok(None)
    }
    /// Optional pre-allocated per-slot interrupt handle for resident Guest
    /// backends. Bound inline under the existing domain/control entry locks,
    /// avoiding extra lock round-trips per task slice.
    fn resident_interrupt(
        _: &mut Self::Engine,
    ) -> Option<alloc::sync::Arc<dyn ExecutionInterrupt>> {
        None
    }
    /// Begin one worker assignment before binding its interrupt. A backend may
    /// retain a bounded execution budget across short syscall returns. Direct
    /// and quiesced CPU calls retain their existing per-call lifetime.
    fn begin_execution(
        engine: &mut Self::Engine,
    ) -> Result<Option<alloc::sync::Arc<dyn ExecutionInterrupt>>, CpuFault<A>> {
        Self::execution_interrupt(engine)
    }
    /// Release assignment-local host resources on the original worker before
    /// parking, switching tasks, returning a fault, or completing a caught panic.
    /// Called even when entry/binding failed; default backends compile to a no-op.
    fn finish_execution(_: &mut Self::Engine) {}
    /// Complete any worker-local deferred register state before observing or
    /// replacing architectural state, cloning/migrating this task, or leaving
    /// the assignment (including a caught panic). Ordinary execution methods
    /// always return complete state. Software engines have nothing to do.
    fn materialize_execution_state(&mut self, _: &mut Self::Engine) -> Result<(), CpuFault<A>> {
        Ok(())
    }
    /// Bound this CPU entry with its existing timer; no auxiliary timer actor.
    fn set_execution_deadline(_: &mut Self::Engine, _: Option<trames_shared::time::Instant>) {}
    const FEATURES: A::Features;
    const FEATURE_NAMES: &'static str;
    /// A backend may query its actual execution configuration once at runtime.
    /// Static interpreter profiles keep the existing constants by default.
    fn features() -> A::Features {
        Self::FEATURES
    }
    fn feature_names() -> &'static str {
        Self::FEATURE_NAMES
    }
    /// Automatic guest VA placement for this backend; fixed mappings retain
    /// the guest architecture range. Queried only during image construction.
    const VA_LIMIT: u64 = trames_memory::ADDRESS_LIMIT;
    const EXACT_INSTRUCTIONS: bool;
    fn new(pc: u64, sp: u64) -> Self;
    fn sp(&self) -> u64;
    fn set_sp(&mut self, value: u64);
    fn set_pc(&mut self, value: u64);
    fn set_tls(&mut self, value: u64);
    fn architectural_state(&self) -> A::State;
    fn restore_architectural_state(&mut self, state: &A::State);
    /// Optional Linux SME ABI; interpreters incur no extra register storage.
    fn sme_config(&self) -> Option<SmeConfig> {
        None
    }
    fn sme_lengths() -> &'static [u16] {
        &[]
    }
    fn set_sme_config(&mut self, _: SmeConfig) {}
    fn sme_state(&self) -> Option<&SmeState> {
        None
    }
    fn set_sme_state(&mut self, _: Option<Box<SmeState>>) {}
    fn fork_cpu(&self, _: bool) -> Self {
        self.clone()
    }
    fn inherit_exec(&mut self, _: &Self) {}
    fn set_native_calls(&mut self, enabled: bool);
    fn set_vulkan_calls(&mut self, enabled: bool);
    fn set_video_calls(&mut self, _enabled: bool) {}
    fn set_audio_calls(&mut self, _enabled: bool) {}
    /// Exact engines use a one-instruction budget; hardware engines arm their
    /// architectural single-step exception through this task-local hook.
    fn set_single_step(&mut self, _enabled: bool) {}
    /// Refresh the guest-visible Runtime slot before returning to user code.
    fn set_processor(&mut self, _processor: u32) {}
    /// Describe the same Runtime CPU set to instruction-level topology queries.
    /// Existing backends keep their original per-slot behavior.
    fn set_processor_topology(&mut self, processor: u32, _count: u32) {
        self.set_processor(processor);
    }
    /// Configuration for an independent program in this session. Never
    /// inspect another running thread's registers to start an image.
    fn execution_options(&self) -> Self::Options {
        Self::Options::default()
    }
    fn set_execution_options(&mut self, _: Self::Options) {}
    /// Software backends can retire a reached RET without entering a new CPU
    /// slice. The caller has committed HLT and supplies remaining exact credit.
    /// Hardware keeps its architectural exception/BTI return path.
    #[cfg(not(target_os = "none"))]
    fn native_return(&mut self, _: &mut Self::Access, _: u64) -> bool {
        false
    }
    #[cfg(not(target_os = "none"))]
    fn inline_native_calls(&self) -> bool {
        false
    }
    /// Opt in only when every production atomic uses the typed/shared model.
    fn shared_raw_memory(&self) -> bool {
        false
    }
    fn clear_exclusive(&mut self);
    fn fault_retired(&self) -> u64;
    fn decode_stats(&self) -> DecodeStats;
    #[cfg(not(target_os = "none"))]
    fn run(
        &mut self,
        engine: &mut Self::Engine,
        memory: &mut Memory,
        budget: u64,
    ) -> SliceOutcome<A>;
    /// Only hardware with its own deadline and no instruction accounting
    /// can use an exclusive mapping window. Every exit is handled normally.
    const QUIESCED: Option<Quiesced<Self, A>> = None;
    /// Precise runs (perf or single-step) always use the ordinary entry.
    #[cfg(not(target_os = "none"))]
    const PARKABLE: Option<Parkable<Self, A>> = None;
    /// A resident CPU uses the current mm and its own timer. The mapping
    /// borrow cannot be replaced by another worker while executing.
    #[cfg(target_os = "none")]
    fn run_resident(
        &mut self,
        engine: &mut Self::Engine,
        memory: &mut Self::Access,
        precise: bool,
        control: &impl SliceControl,
    ) -> SliceOutcome<A>;
    /// Choose the address space before ELF segments and the initial stack
    /// are written. Only software CPUs requiring local aliases opt into them.
    fn image_memory(limit: usize) -> Memory {
        Memory::unprojected(limit)
    }
    /// Establish the backend's root before TaskAccess::attach_prepared.
    /// A CPU that only supplies traps still needs a usable address space.
    fn initialize_mm(memory: &mut Memory) -> Result<(), MemoryError>;
    fn bind_access(_: &mut Self::Access) {}
    fn take_hardware_wait(
        _: &mut Self::Engine,
    ) -> Option<alloc::sync::Arc<trames_memory::HardwareWait>> {
        None
    }
    /// The ordinary Hosted entry. Only instruction-counting engines receive
    /// credit. A precise observation (perf, debugger, finite limit) still
    /// requires a precise boundary on a CPU with its own timer. A backend
    /// that defers FP/TLS across a syscall must materialize before observation
    /// and on every assignment exit before finish_execution.
    #[cfg(not(target_os = "none"))]
    fn run_scheduled(
        &mut self,
        engine: &mut Self::Engine,
        memory: &mut Self::Access,
        instructions: Option<u64>,
        precise: bool,
    ) -> SliceOutcome<A>;
    /// Execute synchronous native calls inside the existing CPU entry. A
    /// deferred call returns the original pending HLT without retiring it.
    #[cfg(not(target_os = "none"))]
    fn run_scheduled_native<H: NativeHandler<Self::Access>>(
        &mut self,
        engine: &mut Self::Engine,
        memory: &mut Self::Access,
        budget: u64,
        precise: bool,
        _handler: &mut H,
    ) -> SliceOutcome<A> {
        self.run_scheduled(engine, memory, Some(budget), precise)
    }
}

/// Existing ARM-only session/native-call paths state their dependency explicitly.
/// This marker adds no state or forwarding call. New x86 engines implement
/// `Cpu<X86_64Abi>` directly and never implement `Registers::x()`.
pub trait Aarch64Cpu:
    Cpu<Aarch64Abi> + Registers + trames_execution::SyscallRegisters<Aarch64Abi>
{
}
impl<C: Cpu<Aarch64Abi> + Registers> Aarch64Cpu for C {}

/// Hardware LP64 task boundary, with x86 syscall roles and no ARM register API.
pub trait X86_64Cpu:
    Cpu<trames_execution::X86_64Abi> + trames_execution::SyscallRegisters<trames_execution::X86_64Abi>
{
}
impl<
        C: Cpu<trames_execution::X86_64Abi>
            + trames_execution::SyscallRegisters<trames_execution::X86_64Abi>,
    > X86_64Cpu for C
{
}

#[cfg(test)]
mod architecture_tests;
