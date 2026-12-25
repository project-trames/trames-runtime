// SPDX-License-Identifier: GPL-3.0-or-later
//! Real Runtime ELF/syscalls/signals through the product Cpu<X86_64Abi> backend.
#![recursion_limit = "1024"]
#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
fn main() {
    eprintln!("requires Linux/amd64 KVM");
    std::process::exit(2);
}
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn main() {
    if let Err(error) = run() {
        eprintln!("amd64 backend Runtime integration failed: {error}");
        std::process::exit(1);
    }
}
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn run() -> Result<(), Box<dyn std::error::Error>> {
    use trames_engine::{Cpu as _, CpuFault, SliceOutcome};
    use trames_execution::{ArchitecturalState, X86_64Abi};
    use trames_kernel::signal::{Action, Fault, IoRoutes, IoTask, Signals};
    use trames_kvm::x86_64::{Cpu, Engine};
    use trames_linux_abi::{CapturedOutput, Linux, SyscallReturn};
    use trames_memory::{Access, Memory, Permissions, PAGE_SIZE};
    const TEXT: u64 = 0x400000;
    const DATA: u64 = 0x1_0000_0000;
    const STACK: u64 = 0x7fff_ffff_e000;
    fn debugger_registers(
        cpu: &mut Cpu,
        signals: &Signals,
    ) -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::Arc;
        // The existing resource graph has recursive Send/Sync obligations.
        fn shared_task_graph<T: Send + Sync>() {}
        let _ = shared_task_graph::<IoTask>;
        let credentials = trames_vfs::Credentials::user(1000, 1000);
        let routes = IoRoutes {
            directory: Arc::default(),
            namespace: Default::default(),
            uid: credentials.uid,
            euid: credentials.euid,
        };
        let tracer = Arc::new(IoTask::default());
        let task = &signals.io;
        for (member, pid, group) in [(&tracer, 42, 1), (task, 7, 42)] {
            member.credentials().publish(&credentials);
            routes.directory.publish_task(member, pid, pid, group);
        }
        let parentage = Arc::new(trames_kernel::task_parent::Parentage::default());
        parentage.set_parent_thread(42);
        task.bind_parentage(&parentage);
        let child = Arc::new(trames_kernel::children::Child::default());
        let waits = Arc::new(trames_kernel::children::Children::default());
        task.lifecycle()
            .bind(&child, Some(tracer.lifecycle()), 7, credentials.uid);
        child.attach(Some(&waits), 7, 42, credentials.uid);
        let mut memory = Memory::default();
        memory.map(0x1000, PAGE_SIZE, Permissions::RW)?;
        routes.ptrace(task, [0; 6], &mut memory)?; // TRACEME binds original parent.
        assert!(task.trace_point(5, None, || cpu.architectural_state()));
        for (kind, base, len) in [(1, 0x1100u64, 216u64), (2, 0x1200, 512)] {
            memory.write_array(0x1000, base.to_le_bytes())?;
            memory.write_array(0x1008, len.to_le_bytes())?;
            routes.ptrace(&tracer, [0x4204, 7, kind, 0x1000, 0, 0], &mut memory)?;
            assert_eq!(memory.read_u64(0x1008)?, len);
            if kind == 1 {
                memory.write_array(base + 4 * 8, 0xfeedu64.to_le_bytes())?;
            } else {
                memory.write(base + 400, &[0x5a; 16])?;
            }
            routes.ptrace(&tracer, [0x4205, 7, kind, 0x1000, 0, 0], &mut memory)?;
        }
        routes.ptrace(&tracer, [17, 7, 0, 0, 0, 0], &mut memory)?; // DETACH publishes override.
        assert!(!task.trace_stopped());
        cpu.restore_architectural_state(
            &task
                .take_trace_update()
                .ok_or("missing original tracee update")?,
        );
        assert_eq!(cpu.state.regs.rbp, 0xfeed);
        assert_eq!(&cpu.state.fp.0[400..416], &[0x5a; 16]);
        Ok(())
    }
    fn execute(
        memory: &mut Memory,
        linux: &mut Linux,
        engine: &mut Engine,
        marker: u64,
    ) -> Result<usize, Box<dyn std::error::Error>> {
        let mut cpu = Cpu::new(TEXT, STACK);
        cpu.state.regs.r15 = marker;
        cpu.state.fp.0[..2].copy_from_slice(&0x0b7fu16.to_le_bytes());
        cpu.state.fp.0[24..28].copy_from_slice(&0x3f80u32.to_le_bytes());
        let code = memory.read_array::<4096>(TEXT)?;
        let mapped = memory.mapped_bytes();
        let mut output = CapturedOutput::default();
        let mut signals = Signals::default();
        debugger_registers(&mut cpu, &signals)?;
        signals.actions.set(
            11,
            Action {
                handler: TEXT + 0x400,
                flags: 0x0400_0004,
                restorer: TEXT + 0x480,
                mask: 0,
            },
        );
        let mut calls = 0usize;
        let mut saved_fault = None;
        let mut signal_returned = false;
        let mut protected = None;
        for _ in 0..256 {
            match cpu.run(engine, memory, 0) {
                SliceOutcome::Yield { .. } => continue,
                SliceOutcome::Fault(CpuFault::Memory { pc, error }) => {
                    assert_eq!(calls, 6);
                    assert_eq!(pc, TEXT + 0x300);
                    assert_eq!(
                        (
                            cpu.state.trap,
                            cpu.state.error_code,
                            cpu.state.fault_address
                        ),
                        (14, 7, DATA + 0x308)
                    );
                    assert_eq!(
                        memory.read_array::<4096>(DATA)?,
                        protected.ok_or("missing mprotect snapshot")?
                    );
                    assert!(saved_fault.is_none());
                    let fault = Fault::memory(pc, &error);
                    assert_eq!(
                        (fault.signal, fault.code, fault.address),
                        (11, 2, DATA + 0x308)
                    );
                    saved_fault = Some(cpu.state.clone());
                    assert!(signals.force_fault_for::<X86_64Abi>(fault));
                    let (sig, shared) = signals
                        .select(false, false)
                        .ok_or("missing synchronous signal")?;
                    let info = signals.take_signal(sig, shared);
                    let pending = signals.enter_pending(
                        &mut cpu.state,
                        memory,
                        sig,
                        *info,
                        signals.actions.get(sig as usize),
                    )?;
                    assert!(pending.is_none(), "fixture stack is resident");
                    assert!(!signals.io.has_pending_frame());
                    assert_eq!(signals.io.context.lock().unwrap().frames, 1);
                    continue;
                }
                SliceOutcome::Fault(error) => {
                    return Err(format!("unexpected backend fault: {error}").into())
                }
                SliceOutcome::Syscall { .. } => {}
                _ => return Err("unexpected native-call exit in original amd64 ELF".into()),
            }
            assert_eq!(memory.read_array::<4096>(TEXT)?, code);
            assert_eq!(memory.read_u64(DATA + 0x300)?, marker);
            if let Some(saved) = &saved_fault {
                if !signal_returned {
                    let entry = cpu.state.syscall_entry(TEXT + 0x4c0);
                    assert_eq!(
                        (entry.dispatch_number(), entry.resume_pc),
                        (15, TEXT + 0x4c2)
                    );
                    assert_eq!((cpu.state.regs.r12, cpu.state.regs.r15), (0, 0));
                    assert_eq!(cpu.state.fp, Default::default());
                    assert!(signals.return_pending(&mut cpu.state, memory)?.is_none());
                    assert!(!signals.io.has_pending_frame());
                    assert_eq!(cpu.state.orig_rax, u64::MAX);
                    assert_eq!((signals.frames, signals.mask), (0, 0));
                    assert_eq!(
                        (cpu.state.regs.rip, cpu.state.regs.rsp),
                        (TEXT + 0x500, STACK)
                    );
                    assert_eq!(cpu.state.fp, saved.fp);
                    signal_returned = true;
                    continue;
                }
                let stage = calls - 6;
                let numbers = [9, 10, 11, 9, 11, 60];
                let sites = [0x580, 0x5c0, 0x600, 0x640, 0x680, 0x6c0];
                assert!(stage < 6);
                let entry = cpu.state.syscall_entry(TEXT + sites[stage]);
                assert_eq!(
                    (entry.dispatch_number(), entry.resume_pc),
                    (numbers[stage], TEXT + sites[stage] + 2)
                );
                assert_eq!(
                    (cpu.state.regs.r12, cpu.state.regs.r15, cpu.state.regs.rbp),
                    (saved.regs.r12, marker, 0xfeed)
                );
                assert_eq!(cpu.state.fp, saved.fp);
                assert_eq!(
                    (
                        cpu.state.trap,
                        cpu.state.error_code,
                        cpu.state.fault_address
                    ),
                    (14, 7, DATA + 0x308)
                );
                match linux.dispatch_entry(7, entry, memory, &mut output) {
                    SyscallReturn::Exit(code) => {
                        assert_eq!((stage, code), (5, 0));
                        assert_eq!(memory.read_array::<5>(DATA + 0x200)?, *b"hello");
                        assert_eq!(output.stdout.read(5), b"hello");
                        return Ok(calls + 1);
                    }
                    SyscallReturn::Return(value) => {
                        assert_eq!(
                            value,
                            if numbers[stage] == 9 {
                                0x4000_0000_0000
                            } else {
                                0
                            }
                        );
                        if numbers[stage] == 9 {
                            assert_eq!(memory.mapped_bytes(), mapped + 0x100000);
                        }
                        if numbers[stage] == 11 {
                            assert_eq!(memory.mapped_bytes(), mapped);
                            assert!(memory.check(0x4000_0000_0000, 1, Access::Read).is_err());
                        }
                        calls += 1;
                        cpu.state.set_syscall_result(value);
                        continue;
                    }
                    SyscallReturn::Deferred => {
                        return Err("unexpected deferred fixture mmap".into())
                    }
                }
            }
            let numbers = [257, 1, 8, 0, 1, 10];
            let sites = [0x40, 0x80, 0xc0, 0x100, 0x140, 0x1c0];
            assert!(calls < 6);
            let entry = cpu.state.syscall_entry(TEXT + sites[calls]);
            assert_eq!(
                (entry.dispatch_number(), entry.resume_pc),
                (numbers[calls], TEXT + sites[calls] + 2)
            );
            let SyscallReturn::Return(value) = linux.dispatch_entry(7, entry, memory, &mut output)
            else {
                return Err("unexpected blocking fixture syscall".into());
            };
            match calls {
                0 => assert!(value < 1024),
                1 | 3 | 4 => assert_eq!(value, 5),
                _ => assert_eq!(value, 0),
            };
            if calls == 5 {
                protected = Some(memory.read_array::<4096>(DATA)?);
            }
            calls += 1;
            cpu.state.set_syscall_result(value);
        }
        Err("backend ELF integration exceeded its bound".into())
    }
    let elf = std::fs::read(
        std::env::args()
            .nth(1)
            .ok_or("usage: amd64-runtime USER.elf")?,
    )?;
    let mut image = trames_elf::load_for::<X86_64Abi>(&elf, 8 * 1024 * 1024)?;
    assert_eq!(image.entry, TEXT);
    image
        .memory
        .map(STACK - PAGE_SIZE, PAGE_SIZE, Permissions::RW)?;
    let mut parent = image.memory;
    let mut linux = Linux::new(0);
    let mut engine = Engine::default();
    let parent_calls = execute(&mut parent, &mut linux, &mut engine, 0x1234)?;
    let mut child = parent.try_fork_for(8)?;
    child.protect(DATA, PAGE_SIZE, Permissions::RW)?;
    let mut child_linux = linux.clone_with_resources(false, false, false);
    let child_calls = execute(&mut child, &mut child_linux, &mut engine, 0x5678)?;
    assert_eq!(parent.read_u64(DATA + 0x300)?, 0x1234);
    assert_eq!(child.read_u64(DATA + 0x300)?, 0x5678);
    drop(engine);
    assert_eq!(parent.read_array::<5>(DATA + 0x200)?, *b"hello");
    assert_eq!(child.read_array::<5>(DATA + 0x200)?, *b"hello");
    println!("{{\"hardware_executed\":true,\"cpu_trait_x86_64\":true,\"product_storage\":true,\"real_linux_syscalls\":{},\"rt_sigreturns\":2,\"signal_restored_gpr_fp\":true,\"original_task_signal_continuations\":true,\"ptrace_register_updates_executed\":true,\"sparse_mmap_remap_zeroed\":true,\"cow_isolated\":true,\"memory_survives_worker\":true,\"production_session\":false}}",parent_calls+child_calls);
    Ok(())
}
