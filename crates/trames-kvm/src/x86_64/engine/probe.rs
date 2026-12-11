// SPDX-License-Identifier: GPL-3.0-or-later
//! Cold diagnostics use the original executor, monitor, mappings and timer.
use super::*;
use crate::{Doctor, ProbeOptions, ProbeReport, Transport};
use trames_execution::X86_64Registers;
use trames_memory::{parallel::Registry, Memory, Permissions};

core::arch::global_asm!(include_str!("probe.S"), options(att_syntax));
unsafe extern "C" {
    static trames_amd64_probe_start: u8;
    static trames_amd64_probe_resume: u8;
    static trames_amd64_probe_end: u8;
    static trames_amd64_memory_start: u8;
    static trames_amd64_memory_store: u8;
    static trames_amd64_memory_hole: u8;
    static trames_amd64_memory_private: u8;
    static trames_amd64_memory_end: u8;
    static trames_amd64_busy_start: u8;
    static trames_amd64_busy_branch: u8;
    static trames_amd64_busy_end: u8;
}
const CODE: u64 = 0x400000;
const DATA: u64 = 0x1_0000_0000;
const VALUE: u64 = 0x2345;
const WARMUP: u32 = 16;
fn require(ok: bool, message: &str) -> Result<()> {
    if ok {
        Ok(())
    } else {
        Err(Error(format!("amd64 probe: {message}")))
    }
}
fn offset(start: *const u8, end: *const u8) -> Result<usize> {
    (end as usize)
        .checked_sub(start as usize)
        .filter(|n| *n > 0 && *n <= PAGE)
        .ok_or_else(|| Error("amd64 probe fixture exceeds one 4 KiB page".into()))
}
fn image(start: *const u8, end: *const u8) -> Result<Memory> {
    let length = offset(start, end)?;
    // SAFETY: all callers supply paired immutable linker symbols in probe.S.
    let bytes = unsafe { std::slice::from_raw_parts(start, length) };
    let mut memory = Memory::default();
    memory
        .map(CODE, PAGE as u64, Permissions::RW)
        .map_err(memory_error)?;
    memory.write(CODE, bytes).map_err(memory_error)?;
    memory
        .protect(CODE, PAGE as u64, Permissions::RX)
        .map_err(memory_error)?;
    memory
        .map(DATA, (2 * PAGE) as u64, Permissions::RW)
        .map_err(memory_error)?;
    memory
        .write_array(DATA, VALUE.to_le_bytes())
        .map_err(memory_error)?;
    memory
        .protect(DATA + PAGE as u64, PAGE as u64, Permissions::R)
        .map_err(memory_error)?;
    SharedSpace::prepare(&mut memory, &mut Registry::default()).map_err(memory_error)?;
    Ok(memory)
}
fn memory_error(error: MemoryError) -> Error {
    Error::context("amd64 probe memory", error)
}
fn fault_error(error: Fault) -> Error {
    Error(format!("amd64 probe: {error:?}"))
}
fn initial() -> X86_64UserState {
    let mut state = X86_64UserState::for_exec(CODE, 0x7fff_ffff_e000);
    state.regs = X86_64Registers {
        rax: 0x1000,
        rbx: 0x1001,
        rcx: 0x1002,
        rdx: 0x1003,
        rsi: 0x1004,
        rdi: 0x1005,
        rbp: 0x1006,
        rsp: state.regs.rsp,
        r8: 0x1008,
        r9: 0x1009,
        r10: 0x100a,
        r11: 0x100b,
        r12: 0x100c,
        r13: 0x100d,
        r14: 0x100e,
        r15: 0x100f,
        rip: CODE,
        rflags: 0x246,
    };
    state.fs_base = DATA + 0x100;
    state.gs_base = DATA + 0x200;
    state.fp.0[..2].copy_from_slice(&0x27fu16.to_le_bytes());
    state.fp.0[24..28].copy_from_slice(&0x3fc0u32.to_le_bytes());
    state.fp.0[4] = 0xff; // all eight x87 stack entries are live, TOP=0
    for i in 0..8 {
        let at = 32 + i * 16;
        let significand = 0x8000_0000_0000_0000u64 | ((i as u64) << 56);
        state.fp.0[at..at + 8].copy_from_slice(&significand.to_le_bytes());
        state.fp.0[at + 8..at + 10].copy_from_slice(&0x3fffu16.to_le_bytes());
    }
    for i in 0..16 {
        state.fp.0[160 + i * 16..176 + i * 16]
            .copy_from_slice(&(0x112233445566778899aabbccddee0000u128 + i as u128).to_le_bytes());
    }
    state
}
fn step(
    e: &mut Executor,
    state: &mut X86_64UserState,
    memory: &mut Memory,
    registry: &mut Registry,
    duration: Duration,
) -> Result<Outcome> {
    let mut view = memory
        .parallel_view(registry)
        .ok_or_else(|| Error("probe needs hardware memory".into()))?;
    view.enable_hardware();
    Ok(e.run(state, &mut view, duration))
}
pub(crate) fn probe(host: Doctor, options: &ProbeOptions) -> Result<ProbeReport> {
    require(
        matches!(options.transport, Transport::Auto | Transport::Out),
        "select auto or out for amd64",
    )?;
    let mut executor = Executor::new()?;
    let mut registry = Registry::default();
    registry.use_hardware();
    let baseline = initial();
    let mut state = baseline.clone();
    let (elapsed, run_calls) = {
        let mut memory = image(
            &raw const trames_amd64_probe_start,
            &raw const trames_amd64_probe_end,
        )?;
        let mut view = memory
            .parallel_view(&mut registry)
            .ok_or_else(|| Error("probe needs hardware view".into()))?;
        view.enable_hardware();
        executor.machine.restore(&state)?;
        executor.synchronize(&view).map_err(fault_error)?;
        executor
            .map_page(&mut view, CODE, Access::Execute, &state)
            .map_err(fault_error)?;
        let resume = CODE
            + offset(
                &raw const trames_amd64_probe_start,
                &raw const trames_amd64_probe_resume,
            )? as u64;
        let end = Instant::now() + options.deadline;
        // SAFETY: the vCPU and its run mapping outlive this same-thread guard.
        let _guard = unsafe {
            executor.timer.arm(
                &raw mut (*executor.machine.run).immediate_exit,
                options.deadline,
            )
        }?;
        let mut begin = Instant::now();
        let mut calls = 0;
        for index in 0..WARMUP + options.iterations {
            if index == WARMUP {
                begin = Instant::now();
                calls = 0;
            }
            require(Instant::now() < end, "round-trip deadline expired")?;
            require(
                executor.machine.event()? == Event::Doorbell(1),
                "original syscall did not reach OUT",
            )?;
            // event's successful OUT path executes one KVM_RUN and exactly one
            // forced-immediate completion KVM_RUN. No hot counter is installed.
            calls += 2;
            let captured = executor.machine.capture(Location::Restoring)?;
            let mut expected = baseline.regs;
            expected.rax = 39;
            expected.r9 = if index == 0 {
                baseline.regs.rax
            } else {
                0x1000 + u64::from(index) - 1
            };
            expected.rcx = resume;
            expected.r11 = expected.rflags;
            expected.rip = resume;
            require(
                captured.regs == expected && captured.orig_rax == 39,
                "GPR/flags/return value or syscall identity changed",
            )?;
            require(
                captured.fp == baseline.fp
                    && captured.fs_base == baseline.fs_base
                    && captured.gs_base == baseline.gs_base
                    && captured.cs == 0x33
                    && captured.ss == 0x2b
                    && captured.fs_selector == 0
                    && captured.gs_selector == 0,
                "x87/SSE2/TLS/segment state changed",
            )?;
            state = captured;
            state.regs.rax = 0x1000 + u64::from(index);
            executor.machine.restore(&state)?;
        }
        (begin.elapsed().as_nanos(), calls)
    };
    let mut memory = image(
        &raw const trames_amd64_memory_start,
        &raw const trames_amd64_memory_end,
    )?;
    state = initial();
    state.regs.rdi = DATA;
    let private = trames_x86_64::monitor::VIRTUAL_BASE + 0x8000;
    state.regs.rbx = private;
    require(
        matches!(
            step(
                &mut executor,
                &mut state,
                &mut memory,
                &mut registry,
                options.deadline
            )?,
            Outcome::Syscall { .. }
        ),
        "canonical store did not reach syscall",
    )?;
    require(
        memory.read_u64(DATA).map_err(memory_error)? == VALUE + 1,
        "guest store did not reach canonical memory",
    )?;
    let fault = step(
        &mut executor,
        &mut state,
        &mut memory,
        &mut registry,
        options.deadline,
    )?;
    require(
        matches!(fault, Outcome::Fault(Fault::Memory { error: MemoryError::Permission { address, access: Access::Write }, .. }) if address == DATA + PAGE as u64)
            && state.trap == 14
            && state.error_code & 6 == 6
            && state.regs.rip
                == CODE
                    + offset(
                        &raw const trames_amd64_memory_start,
                        &raw const trames_amd64_memory_store,
                    )? as u64,
        "read-only neighbor did not reject the original store",
    )?;
    require(
        memory.read_u64(DATA + PAGE as u64).map_err(memory_error)? == 0,
        "read-only neighbor was modified",
    )?;
    memory
        .protect(DATA + PAGE as u64, PAGE as u64, Permissions::RW)
        .map_err(memory_error)?;
    require(
        matches!(
            step(
                &mut executor,
                &mut state,
                &mut memory,
                &mut registry,
                options.deadline
            )?,
            Outcome::Syscall { .. }
        ),
        "permission update did not resume the original store",
    )?;
    require(
        memory.read_u64(DATA + PAGE as u64).map_err(memory_error)? == VALUE + 1
            && memory.read_u64(DATA).map_err(memory_error)? == VALUE + 1,
        "neighbor update changed canonical bytes",
    )?;
    let hole = DATA + (2 * PAGE) as u64;
    let fault = step(
        &mut executor,
        &mut state,
        &mut memory,
        &mut registry,
        options.deadline,
    )?;
    require(
        matches!(fault, Outcome::Fault(Fault::Memory { error: MemoryError::Unmapped(address), .. }) if address == hole)
            && state.trap == 14
            && state.fault_address == hole
            && state.error_code & 5 == 4
            && state.regs.rip
                == CODE
                    + offset(
                        &raw const trames_amd64_memory_start,
                        &raw const trames_amd64_memory_hole,
                    )? as u64,
        "unmapped neighbor did not fault",
    )?;
    state.regs.rip = CODE
        + offset(
            &raw const trames_amd64_memory_start,
            &raw const trames_amd64_memory_private,
        )? as u64;
    let fault = step(
        &mut executor,
        &mut state,
        &mut memory,
        &mut registry,
        options.deadline,
    )?;
    require(
        matches!(fault, Outcome::Fault(_))
            && state.trap == 14
            && state.fault_address == private
            && state.error_code & 5 == 5
            && state.cs == 0x33,
        "user read reached the private ring-0 mailbox",
    )?;
    state.regs.rip = DATA;
    let fault = step(
        &mut executor,
        &mut state,
        &mut memory,
        &mut registry,
        options.deadline,
    )?;
    require(
        matches!(
            fault,
            Outcome::Fault(Fault::Memory {
                error: MemoryError::Permission {
                    address: DATA,
                    access: Access::Execute
                },
                ..
            })
        ) && state.trap == 14
            && state.error_code & 20 == 20,
        "NX data page allowed instruction fetch",
    )?;
    let mut memory = image(
        &raw const trames_amd64_busy_start,
        &raw const trames_amd64_busy_end,
    )?;
    state = initial();
    let before = state.regs.r12;
    let begin = Instant::now();
    let outcome = step(
        &mut executor,
        &mut state,
        &mut memory,
        &mut registry,
        options.deadline.min(Duration::from_millis(10)),
    )?;
    let deadline_elapsed_ns = begin.elapsed().as_nanos();
    require(
        matches!(outcome, Outcome::Yield { .. }) && state.regs.r12 > before,
        "deadline failed to interrupt an executing syscall-free loop",
    )?;
    let mut expected = baseline.regs;
    expected.r12 = state.regs.r12;
    expected.rip = state.regs.rip;
    // INC updates PF/AF/ZF/SF/OF; carry and control flags must survive.
    expected.rflags = (baseline.regs.rflags & !0x8d4) | (state.regs.rflags & 0x8d4);
    let branch = CODE
        + offset(
            &raw const trames_amd64_busy_start,
            &raw const trames_amd64_busy_branch,
        )? as u64;
    require(
        state.regs == expected && (state.regs.rip == CODE || state.regs.rip == branch),
        "deadline changed unrelated GPRs or stopped inside an instruction",
    )?;
    require(
        state.fp == baseline.fp
            && state.fs_base == baseline.fs_base
            && state.gs_base == baseline.gs_base
            && state.cs == 0x33
            && state.ss == 0x2b
            && state.fs_selector == 0
            && state.gs_selector == 0
            && state.orig_rax == u64::MAX,
        "deadline changed x87/SSE2/TLS/segment state or syscall identity",
    )?;
    let (ram_slots, ram_bytes) = executor.vm.registered_memory();
    Ok(ProbeReport {
        host, transport: Transport::Out, hardware_executed: true, guest_page_size: PAGE,
        ram_slots, ram_bytes, syscall_round_trips: options.iterations, warmup_round_trips: WARMUP,
        kvm_run_calls: run_calls,
        measurement_scope: "SYSCALL+ring-0 monitor+OUT/completion KVM_RUN+full state validation/restore, excluding warm-up; registered shared VM RAM reported separately",
        elapsed_ns: elapsed, ns_per_round_trip: elapsed as f64 / f64::from(options.iterations),
        registers_preserved: true, canonical_memory: true, permission_fault: true,
        permission_resume: true, unmapped_fault: true, monitor_isolated: true,
        el1_isolated: None, execute_fault: Some(true), deadline_interrupted: true, deadline_elapsed_ns,
    })
}
