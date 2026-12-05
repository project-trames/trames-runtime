// SPDX-License-Identifier: GPL-3.0-or-later
//! Compare real KVM exception frames with native Linux signals on the same ISA.
#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
fn main() {
    eprintln!("this hardware experiment requires Linux/x86_64");
    std::process::exit(2);
}
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[path = "amd64_kvm/transport.rs"]
pub mod transport;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn main() {
    if let Err(error) = experiment::run() {
        eprintln!("amd64 exception integration failed: {error}");
        std::process::exit(1);
    }
}
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod experiment {
    use super::transport::{self, Result, Vm};
    use trames_execution::X86_64UserState;
    use trames_kernel::signal::{
        x86_64::{classify_exception, Exception},
        Fault,
    };
    use trames_memory::{Memory, Permissions, PAGE_SIZE};

    unsafe extern "C" {
        fn syscall(number: i64, ...) -> i64;
        fn write(fd: i32, bytes: *const core::ffi::c_void, size: usize) -> isize;
        fn _exit(code: i32) -> !;
        fn trames_native_sigreturn();
    }
    core::arch::global_asm!(
        ".text",
        ".global trames_native_sigreturn",
        "trames_native_sigreturn:",
        "mov eax, 15",
        "syscall",
        "ud2"
    );
    #[repr(C)]
    #[derive(Clone, Copy, Debug)]
    struct NativeFault {
        signal: u64,
        code: i64,
        vector: u64,
        error: u64,
        pc: u64,
        address: u64,
        expected_pc: u64,
        expected_address: u64,
    }
    const _: () = assert!(std::mem::size_of::<NativeFault>() == 64);
    unsafe extern "C" fn native_signal(signal: i32, info: *const u8, context: *const u8) {
        // SAFETY: Linux SA_SIGINFO gives the live siginfo/ucontext buffers.
        // These offsets are independently checked by x86_64-signal.c.
        unsafe {
            let gprs = context.add(40).cast::<u64>();
            let record = NativeFault {
                signal: signal as u64,
                code: info.add(8).cast::<i32>().read_unaligned() as i64,
                vector: gprs.add(20).read_unaligned(),
                error: gprs.add(19).read_unaligned(),
                pc: gprs.add(16).read_unaligned(),
                address: info.add(16).cast::<u64>().read_unaligned(),
                expected_pc: gprs.add(7).read_unaligned(), // R15 supplied by the asm case
                expected_address: gprs.add(13).read_unaligned(), // RAX is the tested memory address
            };
            let written = write(1, std::ptr::from_ref(&record).cast(), 64);
            _exit(if written == 64 { 0 } else { 90 });
        }
    }
    fn native_case(case: usize) -> ! {
        #[repr(C)]
        struct Action {
            handler: usize,
            flags: u64,
            restorer: usize,
            mask: u64,
        }
        let action = Action {
            handler: native_signal as *const () as usize,
            flags: 0x0400_0004,
            restorer: trames_native_sigreturn as *const () as usize,
            mask: 0,
        };
        // SAFETY: raw Linux LP64 sigaction, checked UAPI layout and 8-byte mask.
        unsafe {
            for signal in [4i64, 5, 8, 11] {
                assert_eq!(
                    syscall(13, signal, &action, std::ptr::null::<u8>(), 8usize),
                    0
                );
            }
            match case {
                0 => core::arch::asm!(
                    "mov eax, 1",
                    "xor edx, edx",
                    "xor ecx, ecx",
                    "lea r15, [rip + 2f]",
                    "2: div rcx",
                    "ud2",
                    options(noreturn)
                ),
                1 => core::arch::asm!(
                    "lea r15, [rip + 2f]",
                    "2: .byte 0x66, 0x0f, 0x0b",
                    options(noreturn)
                ),
                2 => core::arch::asm!("lea r15, [rip + 2f]", "2: cli", "ud2", options(noreturn)),
                3 => core::arch::asm!("lea r15, [rip + 2f]", "int3", "2: ud2", options(noreturn)),
                4 => core::arch::asm!(
                    "lea r15, [rip + 2f]",
                    "pushfq",
                    "or qword ptr [rsp], 0x100",
                    "popfq",
                    "nop",
                    "2: ud2",
                    options(noreturn)
                ),
                5 => core::arch::asm!(
                    "xor eax, eax",
                    "lea r15, [rip + 2f]",
                    "2: mov rdx, [rax]",
                    "ud2",
                    options(noreturn)
                ),
                7 => core::arch::asm!(
                    "mov eax, 0x7ff8",
                    "lea r15, [rip + 2f]",
                    "2: mov ss, ax",
                    "ud2",
                    options(noreturn)
                ),
                6 | 8 => {
                    let address = syscall(9, 0usize, 4096usize, 3usize, 0x22usize, -1i64, 0usize);
                    assert!(address > 0);
                    (address as *mut u8).write_volatile(0xc3); // materialize a present page
                    if case == 6 {
                        assert_eq!(syscall(10, address, 4096usize, 1usize), 0);
                        core::arch::asm!("lea r15, [rip + 2f]", "2: mov qword ptr [rax], 0", "ud2",
                            in("rax") address, options(noreturn));
                    } else {
                        core::arch::asm!("mov r15, rax", "jmp rax", in("rax") address, options(noreturn));
                    }
                }
                _ => _exit(91),
            }
        }
    }
    fn native(case: usize) -> Result<NativeFault> {
        let output = std::process::Command::new(std::env::current_exe()?)
            .args(["--native", &case.to_string()])
            .output()?;
        if !output.status.success() || output.stdout.len() != 64 {
            return Err(format!(
                "native case {case}: {}, {}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            )
            .into());
        }
        // SAFETY: exact length, fully initialized integer record, unaligned copy.
        let record: NativeFault = unsafe {
            output
                .stdout
                .as_ptr()
                .cast::<NativeFault>()
                .read_unaligned()
        };
        assert_eq!(record.pc, record.expected_pc, "native CPU fault/trap PC");
        if record.vector == 14 {
            assert_eq!(
                record.address, record.expected_address,
                "native precise PF address"
            );
        }
        Ok(record)
    }
    pub fn run() -> Result<()> {
        let args: Vec<_> = std::env::args().collect();
        if args.get(1).is_some_and(|s| s == "--native") {
            native_case(args.get(2).ok_or("native case missing")?.parse()?);
        }
        transport::watchdog(15);
        let image = std::fs::read(args.get(1).ok_or("usage: amd64-kvm-exceptions IMAGE.bin")?)?;
        let vm = Vm::new(&image)?;
        let mut memory = Memory::new(4 * PAGE_SIZE as usize);
        memory.map(0x11000, PAGE_SIZE, Permissions::RX)?;
        memory.map(0x12000, PAGE_SIZE, Permissions::RW)?;
        let vectors = [0, 6, 13, 3, 1, 14, 14, 13, 14];
        let errors = [0, 0, 0, 0, 0, 4, 7, 0x7ff8, 21];
        for case in 0..9usize {
            let oracle = native(case)?;
            let mut initial = X86_64UserState::for_exec(0x11600 + case as u64 * 0x20, 0x12ff0);
            initial.regs.rflags |= 0x400 | if case == 4 { 0x100 } else { 0 };
            initial.regs.rax = match case {
                6 => 0x11000,
                7 => 0x7ff8,
                8 => 0x12000,
                0 => 1,
                _ => 0,
            };
            initial.regs.rbx = 0x1234;
            initial.regs.rbp = 0x5678;
            initial.regs.r8 = 8;
            initial.regs.r9 = 9;
            initial.regs.r10 = 10;
            initial.regs.r11 = 11;
            initial.regs.r12 = 12;
            initial.regs.r13 = 13;
            initial.regs.r14 = 14;
            initial.regs.r15 = 15;
            initial.fs_base = 0x12000;
            initial.gs_base = 0x12100;
            initial.fp.0[..2].copy_from_slice(&0x0b7fu16.to_le_bytes());
            initial.fp.0[24..28].copy_from_slice(&0x3f80u32.to_le_bytes());
            initial.fp.0[160..416].fill(0x5a);
            vm.restore_user(&initial)?;
            assert_eq!(vm.step()?, 2);
            assert_eq!(vm.doorbell()?, 2);
            assert!(vm.checkpoint_user().is_err());
            vm.complete_io()?;
            let mut state = vm.checkpoint_user()?;
            assert_eq!(
                (state.trap, state.error_code),
                (vectors[case], errors[case])
            );
            assert_eq!(
                (state.trap, state.error_code),
                (oracle.vector, oracle.error)
            );
            let expected_pc = match case {
                3 | 4 => initial.regs.rip + 1,
                8 => 0x12000,
                _ => initial.regs.rip,
            };
            assert_eq!(
                state.regs.rip, expected_pc,
                "precise CPU supplied PC, case {case}"
            );
            let mut expected = initial.clone();
            expected.regs.rip = expected_pc;
            expected.regs.rflags = state.regs.rflags;
            assert_eq!(
                state.regs, expected.regs,
                "all user GPRs survive exception entry"
            );
            assert_eq!(state.regs.rflags & 0x700, initial.regs.rflags & 0x700);
            assert_eq!((state.cs, state.ss), (0x33, 0x2b));
            assert_eq!(
                (state.fs_base, state.gs_base),
                (initial.fs_base, initial.gs_base)
            );
            assert_eq!(state.fp, initial.fp);
            let fault = match classify_exception(&state, vm.debug_status())
                .ok_or("unsupported user exception")?
            {
                Exception::Signal(fault) => fault,
                Exception::PageFault { address, access } => {
                    assert_eq!(
                        address,
                        match case {
                            5 => 0,
                            6 => 0x11000,
                            8 => 0x12000,
                            _ => unreachable!(),
                        }
                    );
                    let error = memory
                        .check(address, 1, access)
                        .expect_err("original Memory rejects this fixture access");
                    Fault::memory(state.regs.rip, &error)
                }
            };
            assert_eq!(
                (u64::from(fault.signal), i64::from(fault.code)),
                (oracle.signal, oracle.code)
            );
            if matches!(case, 6 | 8) {
                assert_eq!(fault.address, state.fault_address);
            } else if !matches!(case, 0 | 1 | 4) {
                assert_eq!(fault.address, oracle.address);
            } else if matches!(case, 0 | 1 | 4) {
                assert_eq!(fault.address, state.regs.rip);
                assert_eq!(oracle.address, oracle.pc);
            }
            state.regs.rip = 0x11780;
            state.regs.rflags &= !0x100; // debugger stops stepping before resumed execution
            vm.restore_user(&state)?;
            assert_eq!(vm.step()?, 2);
            assert_eq!(vm.doorbell()?, 1);
            vm.complete_io()?;
            let returned = vm.checkpoint_user()?;
            assert_eq!((returned.regs.rax, returned.regs.rip), (39, 0x117c2));
            assert_eq!(returned.fp, initial.fp);
            assert_eq!(
                (returned.trap, returned.error_code, returned.fault_address),
                (state.trap, state.error_code, state.fault_address),
                "last trap/CR2 belong to the task"
            );
        }
        let previous = vm.user_state();
        vm.fixture_kernel_fault()?;
        assert_eq!(vm.step()?, 2);
        assert_eq!(vm.doorbell()?, 0xef, "trusted faults are host errors");
        vm.complete_io()?;
        assert!(vm.checkpoint_user().is_err());
        assert!(vm.restore_user(&X86_64UserState::default()).is_err());
        assert_eq!(
            vm.user_state(),
            previous,
            "kernel faults cannot overwrite the last user mailbox"
        );
        println!("{{\"hardware_executed\":true,\"native_linux_oracles\":9,\"complete_exception_contexts\":9,\"resumed_syscalls\":9,\"gpr_fp_tls_preserved\":true,\"fault_and_trap_pcs\":true,\"kernel_fault_is_host_error\":true,\"original_memory_fault_policy\":true,\"production_backend\":false}}");
        Ok(())
    }
}
