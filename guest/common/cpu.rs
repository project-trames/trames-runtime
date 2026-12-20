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
use alloc::{boxed::Box, sync::Arc};
use core::sync::atomic::{AtomicBool, Ordering::Relaxed};
use trames_engine::{Cpu, DecodeStats};
use trames_memory::{
    parallel::{MappingRead, Registry, View},
    Memory, MemoryError,
};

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
    pub(crate) fn tickless(&self) -> bool {
        self.tickless
    }
    /// Prepare hardware timer and publish user-execution state before user entry.
    /// Returns `false` if an asynchronous exit request was already observed.
    fn arm(&mut self, precise: bool, pause: Option<&dyn trames_engine::MemoryPause>) -> bool {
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
            && pause.is_some_and(|p| p.can_extend_slice());
        if try_tickless {
            session::enter_exec_state(session::EXEC_USER_TICKLESS);
            if self.exit_requested() {
                session::leave_exec_state();
                return false;
            }
            let p = pause.unwrap();
            if !trames_shared::io_pending() && p.can_extend_slice() {
                self.tickless = true;
                match p.maintenance_deadline() {
                    Some(at) => time::arm(deadline_ticks(at)),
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

    fn renew(&mut self, pause: &dyn trames_engine::MemoryPause) -> bool {
        // A latched interrupt can yield before the next arm(). Consume
        // this expiry exactly once so that yield cannot renew it again.
        if !self.assigned
            || self.tickless
            || !core::mem::take(&mut self.expired)
            || self.exit_requested()
            || self.deadline.is_some()
            || trames_shared::io_pending()
            || !pause.can_extend_slice()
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
pub struct User(pub(crate) State, pub(crate) bool);
#[path = "address_space.rs"]
mod address_space;
use address_space::Active;
pub(crate) use address_space::{Space, Tables};

// The worker owns an installed root only between immediate returns of
// the same assignment. No reference into the job, View or stack survives
// an entry. The ordinary dispatcher still sees the complete user state.
#[derive(Default)]
pub struct Engine {
    timer: Timer,
    active: Option<Active>,
}

impl User {
    fn enter(&mut self, view: &mut View, engine: &mut Engine) -> Result<SliceOutcome, MemoryError> {
        if !engine.active.as_ref().is_some_and(|a| a.matches(view)) {
            engine.active = None;
            engine.active = Some(Active::install(view, self.0.program_counter())?);
        } else {
            #[cfg(session_write_probe)]
            session::local().returns.fetch_add(1, Relaxed);
        }
        let active = engine.active.as_mut().unwrap();
        let view = active.lease.read(view);
        // Cross-mm observers and executable aliases still require their
        // ordinary entry publication even with an unchanged local root.
        active.space.publish(&view, self.0.program_counter())?;
        session::entered();
        self.execute(&view, &active.space, &mut engine.timer)
    }
    // The original Session checks the complete executable stub before
    // resolving authority. Consume the trap before changing signal state.
    pub(crate) fn media_call(
        state: &State,
        view: &MappingRead<'_>,
    ) -> Result<Option<SliceOutcome>, MemoryError> {
        let (module, function) = arch::media_selectors(state);
        let pc = state.program_counter();
        if module == trames_vulkan::PROFILE && function == 1 && arch::media_slot(view, pc)? {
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
            pc: self.0.program_counter(),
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
    type Engine = Engine;
    const MAPPING_IPI: Option<fn(usize)> = if CPUS == 1 { None } else { Some(mapping_ipi) };
    const PREEMPT_IPI: Option<fn(usize)> = if CPUS == 1 { None } else { Some(preempt_ipi) };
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
    fn detach_user_mappings(engine: &mut Engine) {
        engine.active = None;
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
    fn feature_names() -> &'static str {
        arch::names()
    }
    const EXACT_INSTRUCTIONS: bool = false;
    const NATIVE_POINTER_IMPORTS: bool = arch::POINTER_IMPORTS;
    // Memory takes a power-of-two translation window. ELF and UserAbi
    // separately exclude the final guard page of the amd64 Linux range.
    const VA_LIMIT: u64 = <Abi as trames_execution::GuestAbi>::ADDRESS_LIMIT.next_power_of_two();
    fn new(pc: u64, sp: u64) -> Self {
        Self(arch::initial_state(pc, sp), false)
    }
    fn sp(&self) -> u64 {
        self.0.stack_pointer()
    }
    fn set_sp(&mut self, v: u64) {
        self.0.set_stack_pointer(v)
    }
    fn set_pc(&mut self, v: u64) {
        self.0.set_program_counter(v)
    }
    fn set_tls(&mut self, v: u64) {
        self.0.set_thread_pointer(v)
    }
    fn architectural_state(&self) -> State {
        self.0.clone()
    }
    fn restore_architectural_state(&mut self, state: &State) {
        self.0.clone_from(state)
    }
    fn set_native_calls(&mut self, _: bool) {}
    fn set_vulkan_calls(&mut self, enabled: bool) {
        self.1 = enabled;
    }
    fn clear_exclusive(&mut self) {}
    fn fault_retired(&self) -> u64 {
        0
    }
    fn decode_stats(&self) -> DecodeStats {
        Default::default()
    }
    fn prepare_hardware_memory(
        memory: &mut Memory,
        registry: &mut Registry,
    ) -> Result<(), MemoryError> {
        registry.use_hardware_cow();
        memory.prepare_hardware()?;
        memory.get_or_init_execution_state(|| Ok::<_, MemoryError>(Arc::new(Space::default())))?;
        Ok(())
    }
    fn prepare_hardware_view(view: &mut View) {
        view.enable_hardware()
    }
    fn run(&mut self, engine: &mut Engine, memory: &mut Memory, budget: u64) -> SliceOutcome {
        let mut registry = Registry::default();
        if let Err(error) = Self::prepare_hardware_memory(memory, &mut registry) {
            return self.failed(error);
        }
        let Some(mut view) = memory.parallel_view(&mut registry) else {
            return SliceOutcome::Fault(CpuFault::Host("no resident execution view".into()));
        };
        Self::prepare_hardware_view(&mut view);
        let outcome = self.run_parallel(engine, &mut view, budget);
        drop(view);
        match memory.commit_parallel() {
            Ok(()) => outcome,
            Err(e) => self.failed(e),
        }
    }
    fn run_scheduled_memory_pause(
        &mut self,
        engine: &mut Engine,
        memory: &mut Option<Box<View>>,
        _budget: u64,
        precise: bool,
        pause: &mut dyn trames_engine::MemoryPause,
    ) -> SliceOutcome {
        loop {
            let outcome = self.run_inner(
                engine,
                memory.as_deref_mut().expect("active view"),
                precise,
                Some(pause),
            );
            // A timer yield has already detached the root before renew()
            // consults the scheduler. A syscall instead returns to the
            // regular worker with complete registers and no View borrow.
            if precise
                || !matches!(outcome, SliceOutcome::Yield { instructions: 0 })
                || !engine.timer.renew(pause)
            {
                return outcome;
            }
        }
    }
    fn run_parallel(&mut self, engine: &mut Engine, view: &mut View, _: u64) -> SliceOutcome {
        self.run_inner(engine, view, true, None)
    }
}
impl User {
    fn run_inner(
        &mut self,
        engine: &mut Engine,
        view: &mut View,
        precise: bool,
        pause: Option<&dyn trames_engine::MemoryPause>,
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
            && self.0.program_counter() == session::word(109)
        {
            self.damage_vector();
        }
        if !engine.timer.arm(precise, pause) {
            engine.active = None;
            return SliceOutcome::Yield { instructions: 0 };
        }
        let result = self.enter(view, engine);
        session::leave_exec_state();
        #[cfg(session_register_probe)]
        if matches!(
            (session::word(108), &result),
            (1, Ok(SliceOutcome::Syscall { .. }))
        ) || (session::word(108) == 2 && engine.timer.expired)
        {
            self.damage_vector();
        }
        // Only a synchronous syscall may reuse the root. The worker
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
