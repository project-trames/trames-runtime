// SPDX-License-Identifier: GPL-3.0-or-later
//! One Session and its task graph have one compile-time guest architecture.
const _: () = assert!(trames_linux::SessionCall::ALARM == trames_kernel::timers::ALARM);
#[cfg(not(feature = "guest-amd64"))]
pub(crate) use trames_engine::Aarch64Cpu as Cpu;
#[cfg(feature = "guest-amd64")]
pub(crate) use trames_engine::X86_64Cpu as Cpu;
pub(crate) use trames_kernel::GuestAbi;
pub(crate) type CpuFault = trames_engine::CpuFault<GuestAbi>;
pub(crate) type SliceOutcome = trames_engine::SliceOutcome<GuestAbi>;
pub(crate) type LoadedElf = trames_elf::LoadedElfFor<GuestAbi>;
pub(crate) type ElfLoader = trames_elf::LoaderFor<GuestAbi>;
pub(crate) type InitialStack = trames_linux::image::InitialStackFor<GuestAbi>;
pub(crate) type VdsoInstall = trames_linux::vdso::InstallFor<GuestAbi>;
pub(crate) type ControlCall = trames_kernel::signal::ControlCallFor<GuestAbi>;
pub(crate) const ADDRESS_LIMIT: u64 = <GuestAbi as trames_execution::GuestAbi>::ADDRESS_LIMIT;

/// User copies use the selected ABI even after parking. CPU execution still
/// receives the original provider and its hardware export/loan interfaces.
#[inline(always)]
pub(crate) fn user<'a, M: trames_memory::CpuMemory + 'a, R>(
    memory: &'a mut M,
    operation: impl FnOnce(&mut <GuestAbi as trames_memory::UserAbi>::User<'a, M>) -> R,
) -> R {
    use trames_memory::UserAbi;
    GuestAbi::with_user(memory, operation)
}

/// Original-mm custody grants structural pin authority, while byte parameters
/// still enter through the selected user view on the very first attempt.
#[inline(always)]
pub(crate) fn start_memory(
    source: &trames_linux::DirectSyscalls,
    memory: &mut trames_memory::Memory,
    number: u32,
    args: [u64; 6],
    pid: u32,
    target: &alloc::sync::Weak<dyn trames_shared::IoWake>,
) -> Option<trames_linux::IoAttempt> {
    user(memory, |memory| {
        source.start(number, args, memory, pid, target, None)
    })
}
/// Conformance solo admission imports its flock before parking, through the same
/// compile-time user view as the original worker's record-lock path.
#[inline(always)]
#[allow(dead_code)] // Solo executor is conformance-only; also checked by the codegen example.
pub(crate) fn prepare_record_lock(
    linux: &trames_linux::Linux,
    memory: &mut trames_memory::Memory,
    args: [u64; 6],
) -> Result<trames_vfs::RecordLockRequest, trames_vfs::Errno> {
    user(memory, |memory| linux.prepare_record_lock(memory, args))
}
/// A task can be suspended inside at most one accepted syscall. The
/// ordinary resident path does not allocate a continuation.
pub(crate) enum PendingEntry {
    Futex(crate::futex_entry::Call),
    Sleep(trames_kernel::clock::sleep::Sleep),
    #[cfg(feature = "guest-amd64")]
    ArchPrctl(trames_kernel::x86_64::ArchPrctl),
}
#[cfg(not(feature = "guest-amd64"))]
pub(crate) const SYSCALL_BYTES: u64 = 4;
#[cfg(feature = "guest-amd64")]
pub(crate) const SYSCALL_BYTES: u64 = 2;
#[inline(always)]
pub(crate) fn validate_options(options: crate::RuntimeOptions) -> Result<(), crate::RuntimeError> {
    #[cfg(feature = "guest-amd64")]
    if options.pure_accelerator
        || options.native_bsearch
        || options.native_allocator
        || options.video_accelerator
    {
        return Err(crate::RuntimeError::Configuration(
            "amd64 native accelerator trampolines are not connected",
        ));
    }
    let _ = options;
    Ok(())
}
/// A native wire operation still needs its ABI frontend, including ENOSYS and
/// diagnostics for an unknown raw number. Internal handler IDs cannot decide it.
#[inline(always)]
pub(crate) fn native_wire(number: u32) -> bool {
    #[cfg(not(feature = "guest-amd64"))]
    {
        let _ = number;
        false
    }
    #[cfg(feature = "guest-amd64")]
    {
        number == trames_linux::SessionCall::WIRE
    }
}

#[inline(always)]
pub(crate) fn number<C: Cpu>(cpu: &C) -> u32 {
    #[cfg(not(feature = "guest-amd64"))]
    {
        cpu.syscall_number() as u32
    }
    #[cfg(feature = "guest-amd64")]
    {
        use trames_linux::SessionSyscallAbi;
        GuestAbi::session_call(cpu.captured_syscall(0)).number
    }
}
#[inline(always)]
pub(crate) fn arguments<C: Cpu>(cpu: &C) -> [u64; 6] {
    #[cfg(not(feature = "guest-amd64"))]
    {
        cpu.syscall_arguments()
    }
    #[cfg(feature = "guest-amd64")]
    {
        use trames_linux::SessionSyscallAbi;
        GuestAbi::session_call(cpu.captured_syscall(0)).args
    }
}
#[inline(always)]
pub(crate) fn argument<C: Cpu>(cpu: &C, index: usize) -> u64 {
    #[cfg(not(feature = "guest-amd64"))]
    {
        cpu.syscall_argument(index)
    }
    #[cfg(feature = "guest-amd64")]
    {
        arguments(cpu)[index]
    }
}
// Shared retry objects own normalized resource arguments. ARM's original bank
// aliases its return register and retains its old restore operation. On x86 the
// stopped raw entry stays intact in RDI..R9/orig_rax throughout the shared call.
#[inline(always)]
pub(crate) fn restore_argument<C: Cpu>(cpu: &mut C, index: usize, value: u64) {
    #[cfg(not(feature = "guest-amd64"))]
    {
        cpu.set_syscall_argument(index, value);
    }
    #[cfg(feature = "guest-amd64")]
    {
        let _ = (cpu, index, value);
    }
}
#[inline(always)]
pub(crate) fn restore_number<C: Cpu>(cpu: &mut C, number: u64) {
    #[cfg(not(feature = "guest-amd64"))]
    {
        cpu.set_syscall_number(number);
    }
    #[cfg(feature = "guest-amd64")]
    {
        let _ = (cpu, number);
    }
}
#[inline(always)]
pub(crate) fn restart<C: Cpu>(cpu: &mut C) {
    #[cfg(feature = "guest-amd64")]
    cpu.set_syscall_result(cpu.syscall_number());
    cpu.set_pc(cpu.program_counter().wrapping_sub(SYSCALL_BYTES));
}

/// Job-control restart changes the accepted syscall identity. Unlike restoring
/// internal retry arguments, this must update the native original-number slot.
#[inline(always)]
pub(crate) fn restart_sleep_entry<C: Cpu>(cpu: &mut C, absolute: bool) {
    #[cfg(not(feature = "guest-amd64"))]
    cpu.set_syscall_number(if absolute { 115 } else { 128 });
    #[cfg(feature = "guest-amd64")]
    if !absolute {
        cpu.set_syscall_number(219);
    }
}

#[inline(always)]
pub(crate) fn dispatch_task_untraced<C: Cpu>(
    task: u32,
    linux: &mut trames_linux::Linux,
    cpu: &mut C,
    memory: &mut trames_memory::Memory,
    output: &mut impl trames_linux::execution_io::Output,
) -> trames_linux::SyscallOutcome {
    #[cfg(not(feature = "guest-amd64"))]
    {
        linux.dispatch_task_untraced(task, cpu, memory, output)
    }
    #[cfg(feature = "guest-amd64")]
    {
        let entry = cpu.captured_syscall(cpu.program_counter().wrapping_sub(2));
        match linux.dispatch_session_entry_untraced(task, entry, memory, output) {
            trames_linux::SyscallReturn::Return(value) => {
                cpu.set_syscall_result(value);
                trames_linux::SyscallOutcome::Continue
            }
            trames_linux::SyscallReturn::Exit(value) => trames_linux::SyscallOutcome::Exit(value),
            trames_linux::SyscallReturn::Deferred => trames_linux::SyscallOutcome::Deferred,
        }
    }
}

/// Trace closures are evaluated only when a real stop needs a snapshot. Keep
/// materialization inside the closure so a concurrent attach cannot observe a
/// stale FP bank, without adding a register read to untraced syscall returns.
pub(crate) fn execution_state<C: Cpu>(
    cpu: &mut C,
    engine: &mut C::Engine,
) -> trames_kernel::GuestState {
    cpu.materialize_execution_state(engine)
        .expect("materialize stopped CPU before architectural observation");
    cpu.architectural_state()
}

#[inline(always)]
pub(crate) fn syscall_step<C: Cpu>(
    task: &trames_kernel::signal::IoTask,
    cpu: &mut C,
    engine: &mut C::Engine,
) -> bool {
    #[cfg(not(feature = "guest-amd64"))]
    {
        task.trace_syscall_step_stop(|| execution_state(cpu, engine))
    }
    #[cfg(feature = "guest-amd64")]
    {
        task.trace_step_stop(|| execution_state(cpu, engine))
    }
}
#[inline(always)]
pub(crate) fn pending_step<C: Cpu>(
    task: &trames_kernel::signal::IoTask,
    cpu: &mut C,
    engine: &mut C::Engine,
) -> bool {
    #[cfg(not(feature = "guest-amd64"))]
    {
        task.trace_pending_step_stop(|| execution_state(cpu, engine))
    }
    #[cfg(feature = "guest-amd64")]
    {
        let _ = (task, cpu, engine);
        false
    }
}

/// Native C-call arguments never pass through Linux syscall role decoding.
#[inline(always)]
pub(crate) fn native_arguments<C: Cpu>(cpu: &C) -> [u64; 3] {
    [
        cpu.syscall_argument(0),
        cpu.syscall_argument(1),
        cpu.syscall_argument(2),
    ]
}
#[inline(always)]
pub(crate) fn complete_native<C: Cpu>(cpu: &mut C, pc: u64, value: u64, fallback: bool) {
    cpu.set_syscall_result(value);
    #[cfg(not(feature = "guest-amd64"))]
    cpu.set_syscall_argument(1, u64::from(fallback));
    #[cfg(feature = "guest-amd64")]
    cpu.set_syscall_argument(2, u64::from(fallback));
    cpu.set_pc(pc + 4);
}
#[inline(always)]
pub(crate) fn authorize_native(
    registry: &mut trames_accel::native::Registry,
    memory: &impl trames_memory::NativeMemory,
    pc: u64,
    module: u64,
    function: u64,
) -> Result<(), trames_accel::native::Error> {
    #[cfg(not(feature = "guest-amd64"))]
    {
        registry.authorize_stateful(memory, pc, module, function)
    }
    #[cfg(feature = "guest-amd64")]
    {
        registry.authorize_stateful_amd64(memory, pc, module, function)
    }
}

/// A candidate which failed final stub validation still executed the
/// architectural illegal instruction. Only restore exception metadata on
/// permanent rejection, never on a retry or an accepted native operation.
#[cfg(not(feature = "guest-amd64"))]
pub(crate) fn rejected_native<C: Cpu>(_: &mut C, pc: u64) -> CpuFault {
    CpuFault::Trap {
        pc,
        instruction: trames_accel::native::INSTRUCTION,
        signal: 4,
        code: 1,
    }
}

#[cfg(feature = "guest-amd64")]
pub(crate) fn rejected_native<C: Cpu>(cpu: &mut C, pc: u64) -> CpuFault {
    use trames_kernel::signal::x86_64::{classify_exception, Exception};
    let mut state = cpu.architectural_state();
    state.regs.rip = pc;
    state.trap = 6;
    state.error_code = 0;
    state.orig_rax = u64::MAX;
    let Some(Exception::Signal(fault)) = classify_exception(&state, 0) else {
        unreachable!("invalid opcode always delivers a signal");
    };
    cpu.restore_architectural_state(&state);
    CpuFault::Exception(trames_execution::X86_64Exception {
        pc,
        vector: state.trap as u32,
        error_code: state.error_code,
        address: Some(fault.address),
        signal: fault.signal,
        code: fault.code,
    })
}
