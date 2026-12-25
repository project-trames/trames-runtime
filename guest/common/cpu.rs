// SPDX-License-Identifier: GPL-3.0-or-later
//! The address space owns its shared user root and publication journal.
//! ISA code only supplies descriptors,
//! address-space activation and the user register/exception boundary.
use super::{
    arch,
    session::{self, Page, CPUS},
};
use trames_execution::{ArchitecturalState, ExecutionArchitecture};
use trames_kernel::GuestAbi as Abi;
type State = <Abi as ExecutionArchitecture>::State;
type CpuFault = trames_engine::CpuFault<Abi>;
type SliceOutcome = trames_engine::SliceOutcome<Abi>;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, Ordering::Relaxed};
use trames_engine::{Cpu, DecodeStats, SliceControl};
use trames_memory::{HardwareFault, Memory, MemoryError};

use super::{session::deadline_ticks, time};
use core::time::Duration;
use trames_shared::time::Instant;

const QUANTUM: Duration = Duration::from_nanos(trames_kernel::placement::FAIR_QUANTUM_NS);
// As in Hosted WHPX, return to the full worker for accounting at least
// every 16 ms even if all local scheduling checks permit continuation.
const RESIDENCY: Duration = Duration::from_millis(16);

struct CpuInterrupt {
    cpu: usize,
    exit: AtomicBool,
}
impl trames_engine::ExecutionInterrupt for CpuInterrupt {
    fn request_exit(&self) {
        self.exit.store(true, core::sync::atomic::Ordering::Release);
        session::kick_user(self.cpu, false);
    }
    fn request_memory_exit(&self) {
        self.exit.store(true, core::sync::atomic::Ordering::Release);
        session::kick_user(self.cpu, true);
    }
}

#[derive(Default)]
pub struct Timer {
    assigned: bool,
    // The original execution lease owns this bit. Only the scheduler
    // clears it when admitting the next job on this resident worker.
    pending: Option<Arc<AtomicBool>>,
    interrupt: Option<Arc<CpuInterrupt>>,
    quantum: Option<Instant>,
    deadline: Option<Instant>,
    end: Option<Instant>,
    expired: bool,
    tickless: bool,
}
impl Timer {
    pub(crate) fn exit_requested(&self) -> bool {
        self.assigned
            && (self.pending.as_ref().is_some_and(|bit| bit.load(Relaxed))
                || self
                    .interrupt
                    .as_ref()
                    .is_some_and(|ir| ir.exit.load(core::sync::atomic::Ordering::Acquire)))
    }
    // An interrupt delivers events, it does not consume the task's
    // quantum. Reconsider the current owner only after delivery. A timer
    // remains programmed across a device IRQ on both boards.
    pub(crate) fn yield_after_irq(&self, control: &impl SliceControl, ipi: bool) -> bool {
        self.exit_requested()
            || session::was_exec_kicked()
            || trames_shared::io_pending()
            || (self.tickless
                && (ipi || !control.can_extend_slice() || control.maintenance_deadline().is_some()))
    }
    /// Prepare hardware timer and publish user-execution state before user entry.
    /// Returns `false` if an asynchronous exit request was already observed.
    fn arm(&mut self, precise: bool, control: &impl SliceControl) -> bool {
        self.expired = false;
        #[cfg(session_register_probe)]
        // Probe 4 runs the *intact* register workloads under the same
        // forced quantum as the timer corruption control (2).
        let force_timer = matches!(session::word(108), 2 | 4);
        #[cfg(not(session_register_probe))]
        let force_timer = false;
        let try_tickless = !force_timer
            && !precise
            && self.assigned
            && self.deadline.is_none()
            && !trames_shared::io_pending()
            && control.can_extend_slice();
        if try_tickless {
            session::enter_exec_state(session::EXEC_USER_TICKLESS);
            if self.exit_requested() {
                session::leave_exec_state();
                return false;
            }
            if !trames_shared::io_pending() && control.can_extend_slice() {
                self.tickless = true;
                match control.maintenance_deadline() {
                    Some(at) => {
                        let ticks = deadline_ticks(at);
                        time::arm(ticks);
                        if ticks != 0 && control.wake_covered(at) {
                            session::cover_tickless_wake();
                        }
                    }
                    None => time::arm(0),
                }
                return true;
            }
            // Became contended or gained pending I/O between checks; fall back to armed quantum.
        }
        self.tickless = false;
        session::enter_exec_state(session::EXEC_USER_ARMED);
        if self.exit_requested() {
            session::leave_exec_state();
            return false;
        }
        let quantum = *self.quantum.get_or_insert_with(|| {
            let now = Instant::now();
            self.end = Some(now + RESIDENCY);
            now + QUANTUM
        });
        time::arm(deadline_ticks(
            self.deadline.map_or(quantum, |at| at.min(quantum)),
        ));
        true
    }

    pub(crate) fn expired(&mut self) {
        self.expired = true;
        session::preempted();
    }

    fn renew(&mut self, control: &impl SliceControl) -> bool {
        // A latched interrupt can yield before the next arm(). Consume
        // this expiry exactly once so that yield cannot renew it again.
        if !self.assigned
            || self.tickless
            || !core::mem::take(&mut self.expired)
            || self.exit_requested()
            || self.deadline.is_some()
            || trames_shared::io_pending()
            || !control.can_extend_slice()
        {
            return false;
        }
        let now = Instant::now();
        let end = self.end.expect("armed execution timer");
        if now >= end {
            session::residency_ended();
            return false;
        }
        self.quantum = Some((now + QUANTUM).min(end));
        session::renewed();
        true
    }
}
#[derive(Default, Clone)]
pub struct User {
    pub(crate) state: State,
    pub(crate) media: u8,
    #[cfg(target_arch = "aarch64")]
    pub(crate) sme: Option<alloc::boxed::Box<trames_execution::SmeState>>,
    #[cfg(target_arch = "aarch64")]
    pub(crate) sme_config: trames_execution::SmeConfig,
    #[cfg(target_arch = "x86_64")]
    pub(crate) single_step: bool,
}
#[path = "address_space.rs"]
mod address_space;
#[cfg(session_scatter_probe)]
pub(crate) use address_space::probe_user_tables;
use address_space::{Active, Resident};
pub(crate) use address_space::{Space, Tables};

// The execution permit ends with the assignment. A separate CPU-local
// pin can keep a validated translation across handoffs. Fields drop in
// order: relinquish user access before retiring the final hardware root.
#[derive(Default)]
pub struct Engine {
    timer: Timer,
    active: Option<Active>,
    resident: Resident,
}

impl User {
    fn enter(
        &mut self,
        task: &HardwareFault<'_>,
        engine: &mut Engine,
        control: &impl SliceControl,
    ) -> Result<SliceOutcome, MemoryError> {
        if !engine
            .active
            .as_ref()
            .is_some_and(|a| a.matches(task.mm(), &engine.resident))
        {
            engine.active = None;
            engine.active = Some(Active::install(
                task.mm(),
                self.state.program_counter(),
                &mut engine.resident,
            )?);
        } else {
            #[cfg(session_write_probe)]
            session::local().returns.fetch_add(1, Relaxed);
        }
        let space = engine.active.as_ref().unwrap().space();
        if !engine.resident.try_publish() {
            let pc = self.state.program_counter();
            space.publish_explicit(task.mm(), pc)?;
        }
        session::entered();
        self.execute(task, space, &mut engine.timer, control)
    }
    // The original Session checks the complete executable stub before
    // resolving authority. Consume the trap before changing signal state.
    pub(crate) fn media_call(
        media: u8,
        state: &State,
        task: &HardwareFault<'_>,
    ) -> Result<Option<SliceOutcome>, MemoryError> {
        let (module, function) = arch::media_selectors(state);
        let pc = state.program_counter();
        let granted = match module {
            trames_vulkan::PROFILE => media & 1 != 0,
            trames_audio::PROFILE => media & 4 != 0,
            trames_video::PROFILE => media & 2 != 0,
            _ => false,
        };
        if granted && function == 1 && {
            let read = task.mm().read_root().map_err(|wait| wait.fault(pc))?;
            arch::media_slot(pc, |at| read.fetch_instruction(task, at))?
        } {
            return Ok(Some(SliceOutcome::NativeCall {
                instructions: 0,
                pc,
                module,
                function,
            }));
        }
        Ok(None)
    }
    fn failed(&self, error: MemoryError) -> SliceOutcome {
        SliceOutcome::Fault(CpuFault::Memory {
            pc: self.state.program_counter(),
            error,
        })
    }
}
fn mapping_ipi(cpu: usize) {
    // Resident::dispatch uses the scheduler slot as the hardware CPU.
    session::kick_user(cpu, true);
}
fn preempt_ipi(cpu: usize) {
    session::kick_tickless(cpu);
}

impl Cpu<Abi> for User {
    type Access = trames_memory::TaskMemory;
    type Engine = Engine;
    type Options = ();
    const MAPPING_IPI: Option<fn(usize)> = if CPUS == 1 { None } else { Some(mapping_ipi) };
    const PREEMPTION: trames_engine::Preemption = trames_engine::Preemption::LocalTimer {
        kick: if CPUS == 1 { None } else { Some(preempt_ipi) },
    };
    fn bind_worker_pending(engine: &mut Engine, pending: &Arc<AtomicBool>) {
        engine.timer.pending = Some(pending.clone());
    }
    fn resident_interrupt(
        engine: &mut Engine,
    ) -> Option<Arc<dyn trames_engine::ExecutionInterrupt>> {
        engine.timer.assigned = true;
        let cpu = session::trames_guest_cpu();
        let handle = engine
            .timer
            .interrupt
            .get_or_insert_with(|| {
                Arc::new(CpuInterrupt {
                    cpu,
                    exit: AtomicBool::new(false),
                })
            })
            .clone();
        handle.exit.store(false, Relaxed);
        Some(handle)
    }
    fn begin_execution(
        engine: &mut Engine,
    ) -> Result<Option<Arc<dyn trames_engine::ExecutionInterrupt>>, CpuFault> {
        Ok(Self::resident_interrupt(engine))
    }
    fn finish_execution(engine: &mut Engine) {
        session::leave_exec_state();
        time::arm(0);
        engine.active = None;
        engine.timer = Timer {
            pending: engine.timer.pending.take(),
            interrupt: engine.timer.interrupt.take(),
            ..Timer::default()
        };
    }
    fn set_execution_deadline(engine: &mut Engine, at: Option<Instant>) {
        engine.timer.deadline = at;
    }
    fn clock_sample() -> Option<trames_engine::ClockSample> {
        // Session's wall, monotonic and boot samples use this same hardware counter
        // epoch, with no independent host suspend adjustments.
        Some(trames_engine::ClockSample {
            ticks: time::counter(),
            frequency: time::frequency(),
            includes_suspend: true,
        })
    }
    fn counter_frequency() -> u64 {
        time::frequency()
    }
    const FEATURES: <Abi as ExecutionArchitecture>::Features = arch::FEATURES;
    const FEATURE_NAMES: &'static str = arch::NAMES;
    #[cfg(target_arch = "aarch64")]
    fn features() -> <Abi as ExecutionArchitecture>::Features {
        arch::features()
    }
    fn feature_names() -> &'static str {
        arch::names()
    }
    const EXACT_INSTRUCTIONS: bool = false;
    const NATIVE_POINTER_IMPORTS: bool = arch::POINTER_IMPORTS;
    // Memory takes a power-of-two translation window. ELF and UserAbi
    // separately exclude the final guard page of the amd64 Linux range.
    const VA_LIMIT: u64 = <Abi as trames_execution::GuestAbi>::ADDRESS_LIMIT.next_power_of_two();
    fn new(pc: u64, sp: u64) -> Self {
        Self {
            state: arch::initial_state(pc, sp),
            media: 0,
            #[cfg(target_arch = "aarch64")]
            sme: None,
            #[cfg(target_arch = "aarch64")]
            sme_config: Default::default(),
            #[cfg(target_arch = "x86_64")]
            single_step: false,
        }
    }
    #[cfg(target_arch = "aarch64")]
    fn sme_config(&self) -> Option<trames_execution::SmeConfig> {
        arch::sme_available().then_some(self.sme_config)
    }
    #[cfg(target_arch = "aarch64")]
    fn sme_lengths() -> &'static [u16] {
        &[64]
    }
    #[cfg(target_arch = "aarch64")]
    fn set_sme_config(&mut self, config: trames_execution::SmeConfig) {
        if self.sme_config.vl != config.vl {
            self.sme = None;
        }
        self.sme_config = config;
    }
    #[cfg(target_arch = "aarch64")]
    fn sme_state(&self) -> Option<&trames_execution::SmeState> {
        self.sme.as_deref()
    }
    #[cfg(target_arch = "aarch64")]
    fn set_sme_state(&mut self, state: Option<alloc::boxed::Box<trames_execution::SmeState>>) {
        self.sme = state;
    }
    #[cfg(target_arch = "aarch64")]
    fn fork_cpu(&self, shared_vm: bool) -> Self {
        if !shared_vm {
            return self.clone();
        }
        let mut state = self.state.clone();
        state.tpidr2_el0 = 0;
        Self {
            state,
            sme: None,
            sme_config: self.sme_config,
            media: self.media,
        }
    }
    #[cfg(target_arch = "aarch64")]
    fn inherit_exec(&mut self, parent: &Self) {
        self.sme_config = parent.sme_config.exec();
    }
    fn sp(&self) -> u64 {
        self.state.stack_pointer()
    }
    fn set_sp(&mut self, v: u64) {
        self.state.set_stack_pointer(v)
    }
    fn set_pc(&mut self, v: u64) {
        self.state.set_program_counter(v)
    }
    fn set_tls(&mut self, v: u64) {
        self.state.set_thread_pointer(v)
    }
    fn architectural_state(&self) -> State {
        self.state.clone()
    }
    fn restore_architectural_state(&mut self, state: &State) {
        self.state.clone_from(state)
    }
    fn set_native_calls(&mut self, _: bool) {}
    fn set_vulkan_calls(&mut self, enabled: bool) {
        self.media = (self.media & !1) | u8::from(enabled);
    }
    fn set_audio_calls(&mut self, enabled: bool) {
        self.media = (self.media & !4) | (u8::from(enabled) << 2);
    }
    fn set_video_calls(&mut self, enabled: bool) {
        self.media = (self.media & !2) | (u8::from(enabled) << 1);
    }
    #[cfg(target_arch = "x86_64")]
    fn set_single_step(&mut self, enabled: bool) {
        self.single_step = enabled;
    }
    fn clear_exclusive(&mut self) {}
    fn fault_retired(&self) -> u64 {
        0
    }
    fn decode_stats(&self) -> DecodeStats {
        Default::default()
    }
    fn initialize_mm(memory: &mut Memory) -> Result<(), MemoryError> {
        memory.prepare_hardware()?;
        memory.get_or_init_execution_state(|| Ok::<_, MemoryError>(Arc::new(Space::default())))?;
        Ok(())
    }
    fn run_resident(
        &mut self,
        engine: &mut Engine,
        view: &mut trames_memory::TaskMemory,
        precise: bool,
        control: &impl SliceControl,
    ) -> SliceOutcome {
        loop {
            let outcome = self.run_inner(engine, view, precise, control);
            // A timer yield has released its mapping permit before renew()
            // consults the scheduler. A syscall instead returns to the
            // regular worker with complete registers and no active mapping reader.
            if precise
                || !matches!(outcome, SliceOutcome::Yield { instructions: 0 })
                || !engine.timer.renew(control)
            {
                return outcome;
            }
        }
    }
}
impl User {
    fn run_inner(
        &mut self,
        engine: &mut Engine,
        view: &mut trames_memory::TaskMemory,
        precise: bool,
        control: &impl SliceControl,
    ) -> SliceOutcome {
        // IRQs remain masked until user entry. An earlier request is
        // latched here. A later one either interrupts user mode or is
        // observed by the worker on its ordinary return to the kernel.
        if engine.timer.exit_requested() {
            engine.active = None;
            return SliceOutcome::Yield { instructions: 0 };
        }
        // Test images only. Select one transfer boundary, never a Linux
        // syscall number. A fresh assignment at the post-sleep PC excludes
        // immediate returns, including the internal quantum renewal loop.
        #[cfg(session_register_probe)]
        if session::word(108) == 3
            && engine.timer.quantum.is_none()
            && self.state.program_counter() == session::word(109)
        {
            self.damage_vector();
        }
        if !engine.timer.arm(precise, control) {
            engine.active = None;
            return SliceOutcome::Yield { instructions: 0 };
        }
        // End the guarded kernel scope before user entry. The ISA loop
        // receives only the mm and this task's fault policy.
        let result = self.enter(
            &view.guest_fault().with_dirty_tracking(arch::HARDWARE_DIRTY),
            engine,
            control,
        );
        session::leave_exec_state();
        #[cfg(session_register_probe)]
        if matches!(
            (session::word(108), &result),
            (1, Ok(SliceOutcome::Syscall { .. }))
        ) || (session::word(108) == 2 && engine.timer.expired)
        {
            self.damage_vector();
        }
        // Only a synchronous syscall may keep its permit. The worker
        // always calls finish_execution before a checkpoint, blocked IO,
        // exit or migration, including failed or interrupted dispatch.
        if !engine.timer.assigned {
            Self::finish_execution(engine);
        } else if !matches!(result, Ok(SliceOutcome::Syscall { .. })) {
            engine.active = None;
        }
        result.unwrap_or_else(|error| self.failed(error))
    }
}
