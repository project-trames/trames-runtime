// SPDX-License-Identifier: GPL-3.0-or-later
//! Hardware cancellation of uncooperative user code and partial monitor entries.
#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
fn main() {
    eprintln!("this hardware experiment requires Linux/x86_64");
    std::process::exit(2);
}
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[path = "amd64_kvm/interrupt_timer.rs"]
mod interrupt_timer;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[path = "amd64_kvm/transport.rs"]
pub mod transport;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn main() {
    if let Err(error) = run() {
        eprintln!("amd64 KVM interruption experiment failed: {error}");
        std::process::exit(1);
    }
}
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn run() -> transport::Result<()> {
    use std::time::{Duration, Instant};
    use trames_execution::X86_64UserState;
    use trames_x86_64::checkpoint::Location;
    use transport::{CheckpointKind, Vm};
    fn lane(state: &X86_64UserState, register: usize, lane: usize) -> u64 {
        let at = 160 + 16 * register + 8 * lane;
        u64::from_le_bytes(state.fp.0[at..at + 8].try_into().unwrap())
    }
    fn seed(index: u64, entry: u64) -> X86_64UserState {
        let mut task = X86_64UserState::for_exec(entry, 0x12ff0 - index * 0x100);
        task.fs_base = 0x12000 + index * 0x200;
        task.gs_base = task.fs_base + 0x100;
        task.regs.rflags |= index * 0x400;
        task.regs.rax = 10000 + index;
        task.regs.rbx = 20000 + index;
        task.regs.rcx = 30000 + index;
        task.regs.rdx = 40000 + index;
        task.regs.rbp = 50000 + index;
        task.regs.r8 = 60000 + index;
        task.regs.r9 = 70000 + index;
        task.regs.r10 = 80000 + index;
        task.regs.r11 = 90000 + index;
        task.regs.r13 = 100000 + index;
        task.regs.r14 = 110000 + index;
        task.regs.r15 = 120000 + index;
        task.trap = 3;
        task.error_code = 123 + index;
        task.fault_address = 0xabcdef00 + index;
        task.fp.0[4] = 1;
        task.fp.0[32..42].copy_from_slice(&[0, 0, 0, 0, 0, 0, 0, 0x80, 1, 0x40]); // ST0=4
        let fcw = if index == 0 { 0x037fu16 } else { 0x0b7f };
        task.fp.0[..2].copy_from_slice(&fcw.to_le_bytes());
        let mxcsr = if index == 0 { 0x1fc0u32 } else { 0x3f80 };
        task.fp.0[24..28].copy_from_slice(&mxcsr.to_le_bytes());
        for register in 1..16 {
            let at = 160 + 16 * register;
            let values = if register == 1 {
                [1u64, 2]
            } else {
                [100 * index + register as u64, 1000 + register as u64]
            };
            task.fp.0[at..at + 8].copy_from_slice(&values[0].to_le_bytes());
            task.fp.0[at + 8..at + 16].copy_from_slice(&values[1].to_le_bytes());
        }
        task
    }
    fn ordinary(vm: &Vm, task: &X86_64UserState) -> transport::Result<X86_64UserState> {
        vm.restore_user(task)?;
        assert_eq!(vm.step()?, 2);
        assert!(matches!(vm.doorbell()?, 1 | 2));
        vm.complete_io()?;
        vm.checkpoint_user()
    }
    fn trace(vm: &Vm, task: &X86_64UserState) -> transport::Result<Vec<(u64, Location)>> {
        vm.restore_user(task)?;
        vm.fixture_single_step(true)?;
        let mut stops = Vec::new();
        for _ in 0..1024 {
            if vm.stopped_location()? == Some(Location::User) {
                break;
            }
            assert_eq!(vm.stopped_location()?, Some(Location::Restoring));
            stops.push((vm.stopped_pc()?, Location::Restoring));
            assert_eq!(vm.step()?, 4, "return instruction-stop oracle");
        }
        vm.fixture_single_step(false)?;
        // SYSCALL/exception entry clears TF. Stop at the first trusted save
        // instruction before tracing that straight-line kernel segment.
        vm.restore_user(task)?;
        let entry = trames_x86_64::monitor::VIRTUAL_BASE
            + if task.regs.rip == 0x11400 {
                0x100
            } else {
                0x560
            };
        vm.fixture_breakpoint(entry)?;
        assert_eq!(vm.step()?, 4);
        assert_eq!(vm.stopped_pc()?, entry);
        vm.fixture_single_step(true)?;
        for _ in 0..1024 {
            assert_eq!(vm.stopped_location()?, Some(Location::Saving));
            stops.push((vm.stopped_pc()?, Location::Saving));
            match vm.step()? {
                2 => {
                    assert!(
                        vm.checkpoint_interrupted().is_err(),
                        "pending OUT cannot become a task checkpoint"
                    );
                    vm.fixture_single_step(false)?;
                    vm.complete_io()?;
                    return Ok(stops);
                }
                4 => {}
                reason => panic!("unexpected save trace exit {reason}"),
            }
        }
        Err("monitor trace exceeded its bound".into())
    }
    transport::watchdog(25);
    let image = std::fs::read(
        std::env::args()
            .nth(1)
            .ok_or("usage: amd64-kvm-interrupt IMAGE.bin")?,
    )?;
    let vm = Vm::new(&image)?;
    for index in 0..2 {
        let task = seed(index, 0x11600);
        vm.fixture_data(task.fs_base as usize, &(0x11110000 + index).to_le_bytes());
        vm.fixture_data(task.gs_base as usize, &(0x22220000 + index).to_le_bytes());
    }
    let mut precise_stops = 0;
    let mut finished_saves = 0;
    for (entry, expected_kind) in [
        (0x11400, CheckpointKind::Syscall),
        (0x11700, CheckpointKind::Exception),
    ] {
        let task = seed(0, entry);
        let expected = ordinary(&vm, &task)?;
        let stops = trace(&vm, &task)?;
        assert!(stops
            .iter()
            .any(|(_, location)| *location == Location::Saving));
        assert!(stops
            .iter()
            .any(|(_, location)| *location == Location::Restoring));
        for (pc, location) in stops {
            vm.restore_user(&task)?;
            vm.fixture_breakpoint(pc)?;
            assert_eq!(vm.step()?, 4, "precise stop at {pc:#x}");
            assert_eq!(vm.stopped_pc()?, pc);
            vm.fixture_single_step(false)?;
            let checkpoint = vm.checkpoint_interrupted()?;
            let (kind, state) = if location == Location::Restoring {
                (CheckpointKind::Yield, &task)
            } else {
                (expected_kind, &expected)
            };
            assert_eq!(checkpoint.kind, kind, "checkpoint kind at {pc:#x}");
            assert_eq!(&checkpoint.state, state, "full checkpoint at {pc:#x}");
            assert_eq!(checkpoint.finished_save, location == Location::Saving);
            // Resume a partially returned task from its complete mailbox; no
            // old kernel stack/register fragments may enter the new task.
            if checkpoint.kind == CheckpointKind::Yield {
                assert_eq!(ordinary(&vm, &checkpoint.state)?, expected);
            }
            finished_saves += usize::from(checkpoint.finished_save);
            precise_stops += 1;
        }
    }
    let mut tasks = [seed(0, 0x11600), seed(1, 0x11600)];
    let timer = interrupt_timer::Timer::new()?;
    let begin = Instant::now();
    let mut timed_yields = 0;
    for _ in 0..4 {
        for (index, task) in tasks.iter_mut().enumerate() {
            let before = task.clone();
            vm.restore_user(task)?;
            assert_eq!(timer.enter(&vm, Duration::from_millis(3))?, None);
            let checkpoint = vm.checkpoint_interrupted()?;
            assert_eq!(checkpoint.kind, CheckpointKind::Yield);
            assert_eq!(vm.stopped_location()?, Some(Location::User));
            let state = checkpoint.state;
            assert!(
                state.regs.r12 > before.regs.r12,
                "infinite loop made hardware progress"
            );
            let count = lane(&state, 0, 0);
            assert!(count <= state.regs.r12 && state.regs.r12 - count <= 1);
            assert_eq!(lane(&state, 0, 1), 2 * count);
            for register in 1..16 {
                for n in 0..2 {
                    assert_eq!(lane(&state, register, n), lane(&before, register, n));
                }
            }
            assert_eq!(&state.fp.0[..160], &before.fp.0[..160]);
            assert_eq!(state.fs_base, before.fs_base);
            assert_eq!(state.gs_base, before.gs_base);
            assert_eq!(state.regs.rdi, 0x11110000 + index as u64);
            assert_eq!(state.regs.rsi, 0x22220000 + index as u64);
            for (actual, expected) in [
                (state.regs.rax, before.regs.rax),
                (state.regs.rbx, before.regs.rbx),
                (state.regs.rcx, before.regs.rcx),
                (state.regs.rdx, before.regs.rdx),
                (state.regs.rbp, before.regs.rbp),
                (state.regs.rsp, before.regs.rsp),
                (state.regs.r8, before.regs.r8),
                (state.regs.r9, before.regs.r9),
                (state.regs.r10, before.regs.r10),
                (state.regs.r11, before.regs.r11),
                (state.regs.r13, before.regs.r13),
                (state.regs.r14, before.regs.r14),
                (state.regs.r15, before.regs.r15),
                (state.regs.rflags & 0x400, before.regs.rflags & 0x400),
                (state.trap, before.trap),
                (state.error_code, before.error_code),
                (state.fault_address, before.fault_address),
            ] {
                assert_eq!(actual, expected);
            }
            *task = state;
            timed_yields += 1;
        }
    }
    // A real cross-thread request must also interrupt KVM_RUN. This sender is
    // probe stimulus, not a production timer/resource-service thread.
    vm.restore_user(&tasks[0])?;
    let owner = unsafe { libc::pthread_self() } as usize;
    let signal = timer.kick_signal();
    std::thread::scope(|scope| -> transport::Result<()> {
        let sender = scope.spawn(move || {
            std::thread::sleep(Duration::from_millis(5));
            assert_eq!(
                unsafe { libc::pthread_kill(owner as libc::pthread_t, signal) },
                0
            );
        });
        assert_eq!(timer.enter(&vm, Duration::from_secs(2))?, None);
        sender.join().unwrap();
        Ok(())
    })?;
    let checkpoint = vm.checkpoint_interrupted()?;
    assert_eq!(checkpoint.kind, CheckpointKind::Yield);
    assert!(checkpoint.state.regs.r12 > tasks[0].regs.r12);
    vm.restore_user(&checkpoint.state)?;
    // An interrupt already visible before KVM entry must execute no user work.
    unsafe { vm.immediate_exit_pointer().write_volatile(1) };
    assert_eq!(vm.step_interruptible()?, None);
    unsafe { vm.immediate_exit_pointer().write_volatile(0) };
    let before_entry = vm.checkpoint_interrupted()?;
    assert_eq!(before_entry.kind, CheckpointKind::Yield);
    assert_eq!(before_entry.state, checkpoint.state);
    {
        let pending = Vm::new(&image)?;
        pending.restore_user(&tasks[0])?;
        assert_eq!(timer.enter(&pending, Duration::from_millis(3))?, None);
        pending.fixture_pending_invalid_opcode()?;
        assert!(
            pending.checkpoint_interrupted().is_err(),
            "never lose a queued hardware trap"
        );
        assert!(
            pending.restore_user(&tasks[1]).is_err(),
            "never transfer a queued trap to another task"
        );
        assert!(
            pending.user_page(0x11000, None).is_err(),
            "normalize user state before table edits"
        );
    }
    println!("{{\"hardware_executed\":true,\"precise_monitor_stops\":{precise_stops},\"finished_partial_saves\":{finished_saves},\"timed_user_yields\":{timed_yields},\"explicit_kick\":true,\"pre_entry_exit\":true,\"two_task_fp_tls\":true,\"resume_without_user_loss\":true,\"pending_hardware_event_rejected\":true,\"timer_and_kick_elapsed_ns\":{},\"production_session\":false}}", begin.elapsed().as_nanos());
    Ok(())
}
