// SPDX-License-Identifier: GPL-3.0-or-later
//! Real x87/SSE2/TLS switching on one bounded vCPU; no guest interpreter.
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
    if let Err(error) = run() {
        eprintln!("amd64 KVM context experiment failed: {error}");
        std::process::exit(1);
    }
}
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn run() -> transport::Result<()> {
    use trames_execution::{ArchitecturalState, X86_64UserState};
    use transport::Vm;
    fn extended(value: u64) -> [u8; 10] {
        let shift = 63 - value.leading_zeros();
        let mut bytes = [0; 10];
        bytes[..8].copy_from_slice(&(value << (63 - shift)).to_le_bytes());
        bytes[8..].copy_from_slice(&((shift + 16383) as u16).to_le_bytes());
        bytes
    }
    fn lane(fp: &[u8], register: usize, lane: usize) -> u64 {
        let offset = 160 + register * 16 + lane * 8;
        u64::from_le_bytes(fp[offset..offset + 8].try_into().unwrap())
    }
    transport::watchdog(10);
    let image = std::fs::read(
        std::env::args()
            .nth(1)
            .ok_or("usage: amd64-kvm-context IMAGE.bin")?,
    )?;
    let vm = Vm::new(&image)?;
    assert!(
        vm.checkpoint_user().is_err(),
        "initial shim is not a user exit"
    );
    let mut tasks: Vec<_> = (0..2u64)
        .map(|task| {
            let mut state = X86_64UserState::for_exec(0x11400, 0x12ff0 - task * 0x100);
            state.fs_base = 0x12000 + task * 0x200;
            state.gs_base = state.fs_base + 0x100;
            vm.fixture_data(state.fs_base as usize, &(0x1111_0000 + task).to_le_bytes());
            vm.fixture_data(state.gs_base as usize, &(0x2222_0000 + task).to_le_bytes());
            state.regs.rflags |= task * 0x400; // DF survives the shim's FMASK/CLD.
            state.regs.rbx = 100 + task;
            state.regs.rbp = 200 + task;
            state.regs.rdx = 300 + task;
            [
                state.regs.r8,
                state.regs.r9,
                state.regs.r10,
                state.regs.r12,
                state.regs.r13,
                state.regs.r14,
                state.regs.r15,
            ] = [
                400 + task,
                500 + task,
                600 + task,
                700 + task,
                800 + task,
                900 + task,
                1000 + task,
            ];
            let fcw = if task == 0 { 0x037fu16 } else { 0x0b7f };
            state.fp.0[..2].copy_from_slice(&fcw.to_le_bytes());
            state.fp.0[4] = 1; // ST0 contains the only nonempty x87 register.
            state.fp.0[32..42].copy_from_slice(&extended(4 + task * 4));
            state.fp.0[16..24].copy_from_slice(&(0x1234_0000 + task).to_le_bytes());
            let mxcsr = if task == 0 { 0x1fc0u32 } else { 0x3f80 };
            state.fp.0[24..28].copy_from_slice(&mxcsr.to_le_bytes());
            for register in 0..16 {
                let offset = 160 + register * 16;
                let values = match register {
                    0 => [10 + task, 20 + task],
                    1 => [1, 2],
                    _ => [100 * task + register as u64, 10000 + register as u64],
                };
                state.fp.0[offset..offset + 8].copy_from_slice(&values[0].to_le_bytes());
                state.fp.0[offset + 8..offset + 16].copy_from_slice(&values[1].to_le_bytes());
            }
            state
        })
        .collect();
    let mut invalid = tasks[0].clone();
    invalid.fp.0[27] = 0x80; // Reserved MXCSR bit, rejected before any ioctl.
    assert!(vm.restore_user(&invalid).is_err());
    invalid = tasks[0].clone();
    invalid.fs_selector = 7; // No GDT/LDT TLS selectors in this fixture profile.
    assert!(vm.restore_user(&invalid).is_err());
    for round in 0..4u64 {
        for (index, task) in tasks.iter_mut().enumerate() {
            let index = index as u64;
            vm.restore_user(task)?;
            assert_eq!(&vm.checkpoint_user()?, task, "complete install round-trip");
            assert_eq!(vm.step()?, 2, "expected user SYSCALL");
            assert_eq!(vm.doorbell()?, 1);
            assert!(
                vm.checkpoint_user().is_err(),
                "pending OUT is not a checkpoint"
            );
            assert!(
                vm.restore_user(task).is_err(),
                "never transfer pending OUT to another task"
            );
            vm.complete_io()?;
            let mut state = vm.checkpoint_user()?;
            let entry = state.syscall_entry(0x11480);
            assert_eq!((entry.dispatch_number(), entry.resume_pc), (39, 0x11482));
            assert_eq!(state.orig_rax, 39);
            assert_eq!(
                (state.regs.rdi, state.regs.rsi),
                (0x1111_0000 + index, 0x2222_0000 + index)
            );
            assert_eq!(
                (
                    state.fs_base,
                    state.gs_base,
                    state.fs_selector,
                    state.gs_selector
                ),
                (task.fs_base, task.gs_base, 0, 0)
            );
            assert_eq!(
                (state.regs.rbx, state.regs.rbp, state.regs.rsp),
                (100 + index + round, 200 + index, task.regs.rsp)
            );
            assert_eq!(
                (
                    state.regs.rdx,
                    state.regs.r8,
                    state.regs.r9,
                    state.regs.r10,
                    state.regs.r12,
                    state.regs.r13,
                    state.regs.r14,
                    state.regs.r15
                ),
                (
                    task.regs.rdx,
                    400 + index,
                    500 + index,
                    600 + index,
                    700 + index,
                    800 + index,
                    900 + index,
                    1000 + index
                )
            );
            assert_eq!(state.regs.rflags & 0x400, index * 0x400);
            assert_eq!(
                (state.regs.rcx, state.regs.r11),
                (entry.resume_pc, state.regs.rflags)
            );
            assert_eq!(&state.fp.0[..2], &task.fp.0[..2]);
            assert_eq!(&state.fp.0[24..28], &task.fp.0[24..28]);
            assert_eq!(
                vm.fixture_u32(state.fs_base as usize + 8),
                u32::from_le_bytes(task.fp.0[24..28].try_into().unwrap()),
                "guest STMXCSR observes the installed control register"
            );
            assert_eq!(
                vm.fixture_u32(state.gs_base as usize + 8) & 0xffff,
                u32::from(u16::from_le_bytes(task.fp.0[..2].try_into().unwrap())),
                "guest FNSTCW observes the installed x87 control word"
            );
            assert_eq!(&state.fp.0[16..24], &task.fp.0[16..24]);
            assert_eq!(&state.fp.0[32..42], &extended(4 + index * 4 + round + 1));
            assert_eq!(state.fp.0[4], 1);
            for register in 0..16 {
                for n in 0..2 {
                    let expected = lane(&task.fp.0, register, n)
                        + if register == 0 { n as u64 + 1 } else { 0 };
                    assert_eq!(
                        lane(&state.fp.0, register, n),
                        expected,
                        "XMM{register} lane{n}"
                    );
                }
            }
            assert!(state.fp.valid());
            let mut sanitized = state.fp.clone();
            sanitized.sanitize();
            assert_eq!(
                state.fp, sanitized,
                "no ioctl padding/software bytes in user state"
            );
            let result = 42 + index;
            state.set_syscall_result(result);
            assert_eq!(
                state.orig_rax, 39,
                "result must not replace syscall identity"
            );
            state.regs.rdx = result;
            *task = state;
        }
    }
    println!("{{\"hardware_executed\":true,\"vcpu_count\":1,\"host_xsave_bytes\":{},\"task_contexts\":2,\"syscall_checkpoints\":8,\"gpr_preserved\":true,\"x87_arithmetic\":true,\"all_xmm_preserved\":true,\"sse2_arithmetic\":true,\"fp_controls_preserved\":true,\"fs_gs_preserved\":true,\"pending_io_rejected\":true,\"production_backend\":false}}", vm.xsave_buffer_bytes());
    Ok(())
}
