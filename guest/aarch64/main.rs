// SPDX-License-Identifier: GPL-3.0-or-later
//! EL1 boot and dispatch for Linux EL0 programs.
#![no_std]
#![no_main]

extern crate alloc;
use core::arch::{asm, global_asm};
use schedule::{Action, Vectors};
use trames_execution::{Aarch64Abi, Registers, SyscallEntry};
use trames_kernel::sync::guest::Preemption;

#[path = "../common/arena.rs"]
mod arena;
#[path = "../common/image.rs"]
mod boot;
#[path = "../common/counter.rs"]
mod counter;
#[path = "../common/entropy.rs"]
mod entropy;
#[path = "../common/exec.rs"]
mod exec;
mod files;
mod gic;
mod interval;
mod irq;
mod memory;
mod power;
mod process;
#[path = "../common/root.rs"]
mod root;
mod schedule;
mod smp;
mod system_info;
mod time;
#[path = "../common/window.rs"]
mod window;

// EL1 device aliases live above the entire dynamic user window.
const ENTROPY: usize = 0x132000;
// The same image can start a secondary. Treat donated RAM as uninitialized.
const PARALLEL_HEAP: bool = true;
const ZEROED_HEAP: bool = false;
fn boot_memory() -> core::ops::Range<usize> {
    0x190000..0x1b0000
}
const ENDPOINT: u64 = 512 << 20;
static PREEMPT: Preemption = Preemption::new();
// The same privileged CPU identity as scheduler and preemption state.
#[unsafe(no_mangle)]
pub fn trames_guest_cpu() -> usize {
    smp::cpu()
}
#[unsafe(no_mangle)]
pub fn trames_guest_preemption() -> &'static Preemption {
    smp::pin()
}
fn boot_cpu() -> bool {
    smp::cpu() == 0
}

global_asm!(
    ".set kernel_simd, {simd}",
    ".set lose_q31, {negative}",
    ".set clobber_q, {clobber}",
    include_str!("registers.S"),
    include_str!("entry.S"),
    endpoint = const ENDPOINT,
    clobber = const cfg!(clobber_q) as u8,
    negative = const cfg!(lose_q31) as u8,
    simd = const cfg!(kernel_simd) as u8,
);

#[derive(Clone, Copy)]
#[repr(C, align(16))]
struct Frame {
    x: [u64; 31],
    sp: u64,
    pc: u64,
    state: u64,
    tls: u64,
    reserved: u64,
}
const _: () = assert!(size_of::<Frame>() == 288 && core::mem::offset_of!(Frame, pc) == 256);
impl Registers for Frame {
    fn x(&self, index: usize) -> u64 {
        self.x[index]
    }
    fn set_x(&mut self, index: usize, value: u64) {
        self.x[index] = value;
    }
    fn pc(&self) -> u64 {
        self.pc
    }
}

fn store_notify() {
    assert!(!smp::pin().disabled());
    // SAFETY: the doorbell publishes the staged request after registering
    // the waiter. IRQs stay masked until its frame is saved.
    unsafe {
        asm!("dsb ish", "str w0, [x1]", "dmb ish", in("w0") 1u32, in("x1") crate::ENDPOINT + 0x10, options(nostack))
    }
}

#[no_mangle]
extern "C" fn load_user() -> exec::Start {
    time::init();
    memory::init();
    if exec::enabled() {
        // Consume a private provider sample before ELF startup and file IDs.
        assert!(trames_kernel::hash::initialize(memory::entropy::sample()));
        let (start, heap, volume, mut inputs, name) =
            exec::load::<Aarch64Abi>(memory::install, process::check_execute);
        let mut volume = volume;
        let tty = files::interactive().then(|| volume.add_tty().unwrap_or_else(|| finish(0xe01d)));
        // SAFETY: sole boot owner, once, before entering the first task.
        unsafe { volume.attach() }.unwrap_or_else(|| finish(0xe01c));
        // The terminal is inserted into the sorted archive after the
        // loader resolved the program and optional interpreter.
        if let Some(at) = tty {
            for id in core::iter::once(&mut inputs.0).chain(inputs.1.iter_mut()) {
                *id += usize::from(*id >= at);
            }
        }
        files::mount(volume, tty, inputs);
        process::initial_name(name);
        memory::init_program(heap);
        #[cfg(ring_probe)]
        files::ring_fixtures();
        interval::init();
        return start;
    }
    exec::Start {
        entry: boot::load::<Aarch64Abi>(memory::user_page, memory::publish),
        sp: boot::SP,
    }
}

fn count(offset: usize) {
    // SAFETY: per-CPU report area. IRQs remain masked.
    unsafe {
        let p = ((0xa020 + smp::cpu() * 512) as *mut u64).add(offset);
        p.write_volatile(p.read_volatile() + 1);
    }
}

#[no_mangle]
extern "C" fn dispatch(frame: &mut Frame, esr: u64, far: u64, image: *const Vectors) -> Action {
    // SVC #1 is reserved for the entry-only timing image. Preserve the
    // complete user frame without decoding an ordinary Linux call.
    // SAFETY: pinned, immutable supervisor boot record.
    if esr >> 26 == 0x15 && esr & 65535 == 1 && unsafe { (0x11f008 as *const u64).read() } == 1 {
        return Action::Return;
    }
    match esr >> 26 {
        0x15 if esr & 65535 == 0 => {}
        0x20 | 0x24 if memory::fault(far, esr, false) => {
            count(1);
            return Action::Return;
        }
        0x20 | 0x24 if exec::enabled() => {
            if let Some(result) = memory::user_fault(far, esr, frame.x[0]) {
                match result {
                    Ok(true) => return Action::Park,
                    Ok(false) => return Action::Return,
                    Err(_) => {
                        process::fault(7, 2, far);
                        return Action::Deliver;
                    }
                }
            }
            let (number, code) = memory::fault_signal(far, esr);
            process::fault(number, code, far);
            return Action::Deliver;
        }
        _ => {
            // SAFETY: preserve the faulting PC before the terminal MMIO.
            unsafe {
                ((0xa040 + smp::cpu() * 512) as *mut [u64; 3]).write_volatile([esr, frame.pc, far]);
            }
            finish(0xbad2)
        }
    }
    count(0);
    let entry = SyscallEntry::aarch64(frame);
    let number = entry.dispatch_number();
    let mut args = entry.args;
    if exec::enabled() {
        if let Some(action) = process::seccomp::enter(frame, number, args) {
            return action;
        }
        // Linux takes an int option. BPF above sees the original register.
        if number == 167 {
            args[0] = args[0] as u32 as u64;
        }
        match memory::prepare(number, args, frame.sp) {
            Ok(true) => {
                frame.pc -= 4;
                return Action::Park;
            }
            Err(_) => {
                frame.x[0] = (-14i64) as u64;
                return Action::Return;
            }
            Ok(false) => {}
        }
    }
    let result = match number {
        n if exec::enabled() && process::seccomp::local_entry(n, args) => {
            match process::seccomp::control(n, args) {
                Ok(None) => {
                    frame.pc -= 4;
                    return Action::Park;
                }
                Ok(Some(value)) => Ok(value),
                Err(error) => Err(error),
            }
        }
        172 | 178 => Ok(u64::from(schedule::current().query(number).unwrap())),
        92 if exec::enabled() => process::personality(args[0]),
        142 if exec::enabled() => power::reboot(args),
        154..=157 if exec::enabled() => schedule::family::job(number, args),
        173 => Ok(schedule::family::parent()),
        n if trames_kernel::credentials::credential_entry(n, args) && exec::enabled() => {
            process::credential(number, args)
        }
        167 if exec::enabled() => process::prctl(args),
        129..=131 | 138 | 240 if exec::enabled() => schedule::family::send(number, args),
        133 | 137 if exec::enabled() => match process::wait_signal(number, args) {
            Ok(None) => {
                frame.x[0] = (-4i64) as u64;
                return Action::Park;
            }
            Ok(Some(signal)) => Ok(signal),
            Err(4) => {
                frame.x[0] = (-4i64) as u64;
                return Action::Deliver;
            }
            Err(e) => Err(e),
        },
        139 if exec::enabled() => return Action::Sigreturn,
        136 if exec::enabled() => process::control(number, args, frame.sp),
        132 | 134 | 135 => process::control(number, args, frame.sp),
        220 | 435 if exec::enabled() => match schedule::family::create(entry, frame, image) {
            Ok((pid, true)) => {
                frame.x[0] = pid;
                return Action::Park;
            }
            other => other.map(|(id, _)| id),
        },
        434 if exec::enabled() => schedule::family::pidfd_open(args),
        438 if exec::enabled() => schedule::family::pidfd_getfd(args),
        220 => schedule::clone_thread(entry, frame, image),
        221 if exec::enabled() => {
            if !schedule::family::isolated() {
                Err(11)
            } else {
                match files::execve(args) {
                    Ok(files::Launch::Started(start)) => {
                        schedule::exec_frame(frame, start);
                        return Action::Exec;
                    }
                    Ok(files::Launch::Parked) => return Action::Park,
                    Ok(files::Launch::Unmappable) => {
                        schedule::exec_failed();
                        return Action::Deliver;
                    }
                    Err(e) => Err(e),
                }
            }
        }
        95 | 260 if exec::enabled() => match schedule::family::wait(number, args) {
            Some(result) => result,
            None => return Action::Park,
        },
        99 | 100 if exec::enabled() => schedule::robust(number, args),
        163 | 164 | 261 if exec::enabled() => process::limits(number, args),
        97 if exec::enabled() => files::unshare(args[0]),
        96 => Ok(schedule::set_tid_address(args[0])),
        169 if exec::enabled() => time::timeofday(args[0], args[1]),
        278 if exec::enabled() => memory::entropy::get(args),
        283 if exec::enabled() => memory::membarrier(args),
        293 if exec::enabled() => process::register(args),
        153 | 165 if exec::enabled() => interval::query(number, args),
        102 | 103 if exec::enabled() => interval::call(number, args),
        113 | 114 => time::get(number, args[0] as u32, args[1]),
        98 | 101 | 115 => match if number == 98 {
            schedule::futex(args)
        } else {
            time::sleep(number, args)
        } {
            Ok(None) => return Action::Park,
            Ok(Some(value)) => Ok(value),
            Err(code) => Err(code),
        },
        n if exec::enabled() && (trames_kernel::scheduling::call(n) || n == 168) => {
            process::placement(n, args)
        }
        124 => {
            frame.x[0] = 0;
            return Action::Yield;
        }
        222 if !exec::enabled() || args[3] & 0x20 != 0 => memory::mapping(number, args),
        215 | 226 | 233 => memory::mapping(number, args),
        214 => memory::brk(args[0]),
        5..=17
        | 463..=466
        | 19..=22
        | 424..=433
        | 442
        | 441
        | 198..=212
        | 242
        | 243
        | 269
        | 23..=29
        | 32..=41
        | 276
        | 43..=48
        | 436..=437
        | 439
        | 49..=56
        | 452
        | 57
        | 443
        | 59..=68
        | 71..=74
        | 85..=88
        | 78..=84
        | 166
        | 179
        | 279
        | 222
        | 213
        | 223
        | 264..=265
        | 217..=219
        | 267
        | 285
        | 291
            if exec::enabled() && (cfg!(ring_probe) || !matches!(number, 425..=427)) =>
        {
            match files::call(number, args) {
                files::Outcome::Blocked => return Action::Park,
                files::Outcome::Restart => {
                    frame.pc -= 4;
                    return Action::Deliver;
                }
                files::Outcome::Ready(result) => result,
                files::Outcome::Submit => {
                    schedule::park_io(false);
                    store_notify();
                    return Action::Park;
                }
                files::Outcome::Wait => {
                    // Not admitted. No input was copied or side effect
                    // performed. Re-enter the original SVC after wake.
                    frame.pc -= 4;
                    schedule::park_io(true);
                    return Action::Park;
                }
                files::Outcome::Stale => unreachable!(),
            }
        }
        160 | 170 | 171 if exec::enabled() => process::uts(number, args),
        160 => memory::store(
            args[0],
            &trames_kernel::query::uts(b"aarch64", b"trames", b"(none)", false),
        )
        .map(|_| 0),
        // The three boot streams are non-seekable and not TTYs.
        25 | 29 if args[0] as u32 > 2 => Err(9),
        25 if args[1] as u32 == 3 => Ok(u64::from(args[0] as u32 != 0)), // F_GETFL
        29 => Err(25),
        63 => memory::input(args),
        64 => memory::write(args),
        66 => memory::writev(args),
        94 if memory::bank() != 0 => {
            schedule::family::terminate(args[0], false);
            return Action::Exit;
        }
        93 if exec::enabled() && memory::bank() == 0 && schedule::family::isolated() => {
            finish_group(args[0])
        }
        93 => return Action::Exit,
        94 => finish_group(args[0]),
        _ => Err(38),
    };
    if result == Err(38) && exec::enabled() {
        // SAFETY: bounded, single-vCPU launch report. Keep unsupported
        // call numbers visible even when libc falls back successfully.
        unsafe {
            let n = (number as usize).min(511);
            let p = (0xa800 as *mut u64).add(n / 64);
            p.write_volatile(p.read_volatile() | (1 << (n % 64)));
        }
    }
    // A background terminal operation can itself raise SIGTTIN/TTOU
    // before parking. Leave the original arguments intact for retry.
    let io = matches!(
        number,
        29 | 63..=66 | 71 | 202 | 203 | 206 | 207 | 211 | 212 | 242 | 243 | 269
    );
    if result == Err(4) && number == 29 && exec::enabled() && process::restart() {
        frame.pc -= 4;
        return Action::Deliver;
    }
    frame.set_x(
        0,
        result.unwrap_or_else(|e| 0u64.wrapping_sub(u64::from(e))),
    );
    if exec::enabled()
        && (matches!(number, 135 | 293)
            // An immediately interrupted enter can return a positive submission
            // count while a temporary signal mask is still in force.
            || (io || matches!(number, 22 | 441 | 72 | 73 | 129..=131 | 138 | 240 | 424 | 426))
                && process::interruptible())
    {
        Action::Deliver
    } else {
        Action::Return
    }
}

fn finish_group(status: u64) -> ! {
    finish_instance(0x4d350000 | status as u32 & 255)
}

fn finish_instance(code: u32) -> ! {
    if exec::enabled() {
        memory::release_files();
        files::release();
        memory::audit_frames()
    }
    schedule::release_group();
    arena::report();
    finish(code)
}

fn finish(code: u32) -> ! {
    // SAFETY: terminal, supervisor-only device page. No return frame.
    unsafe { asm!("b leave_vm", in("w0") code, options(noreturn, nostack)) }
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
    finish(0xbad3)
}
