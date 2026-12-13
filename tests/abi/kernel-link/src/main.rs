// SPDX-License-Identifier: GPL-3.0-or-later
//! Link and execute a bounded kernel transaction with no libc, host runtime,
//! event driver or external allocator. The test launcher supplies the stack.
//! Only the final test verdict goes through the Linux process exit ABI.
#![no_std]
#![no_main]

extern crate alloc;

mod arena;
use alloc::{sync::Arc, vec::Vec};
use core::{
    cell::RefCell,
    hint::black_box,
    ops::DerefMut,
    sync::atomic::{AtomicUsize, Ordering::Relaxed},
};
use trames_kernel::{
    files::{pipe::PipeData, terminal::Terminal, Table},
    identity::Ids,
    net::channel::Channel,
    sync::{
        mutex::{Mutex, Park, Wake},
        Lock, ShortLocks,
    },
};

// Linux enters both architectures with a 16-byte aligned stack. Do not
// return to an undefined link register or assume an ordinary x86 call frame.
#[cfg(target_arch = "aarch64")]
core::arch::global_asm!(
    ".global _start",
    "_start:",
    "bl kernel_probe",
    "mov x8, #93",
    "svc #0",
    "brk #0"
);
#[cfg(target_arch = "x86_64")]
core::arch::global_asm!(
    ".global _start",
    "_start:",
    "call kernel_probe",
    "mov edi, eax",
    "mov eax, 60",
    "syscall",
    "ud2"
);

#[panic_handler]
fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
    #[cfg(target_arch = "aarch64")]
    unsafe {
        core::arch::asm!("brk #0", options(noreturn, nostack))
    }
    #[cfg(target_arch = "x86_64")]
    unsafe {
        core::arch::asm!("ud2", options(noreturn, nostack))
    }
}

// Single-threaded harness only. A conflicting borrow is a test failure.
// Never use this gate as a preemption or inter-vCPU primitive.
struct Local;
struct Gate<T>(RefCell<T>);
impl<T> From<T> for Gate<T> {
    fn from(value: T) -> Self {
        Self(RefCell::new(value))
    }
}
impl<T> Lock<T> for Gate<T> {
    fn guard(&self) -> impl DerefMut<Target = T> {
        self.0.borrow_mut()
    }
}
impl ShortLocks for Local {
    type Gate<T> = Gate<T>;
}
struct WakeCount(Arc<AtomicUsize>);
impl Wake for WakeCount {
    fn wake(&self) {
        self.0.fetch_add(1, Relaxed);
    }
}
#[no_mangle]
pub extern "C" fn kernel_probe() -> u32 {
    match transaction() {
        Ok(()) => 0,
        Err(errno) => errno,
    }
}

fn transaction() -> Result<(), u32> {
    let tid = Ids::default().allocate().ok_or(10u32)?;
    let mut files = Table::default();
    let reservation = files.reserve::<2>(black_box(64))?;
    let [tx, rx] = files.publish(reservation, [0usize, 1usize]);
    let mut pair = Channel::<u32, Vec<u8>>::new(1, true, 65536);
    let bytes = black_box(b"trames");
    let written = pair
        .send::<false, true>(
            files[&tx],
            bytes,
            Some(&tid),
            None,
            false,
            || unreachable!(),
            |_| unreachable!(),
        )
        .map_err(|e| e.0)?;
    if written != bytes.len() {
        return Err(11);
    }
    let lock = Arc::new(Mutex::<Local, WakeCount>::default());
    let wakes = Arc::new(AtomicUsize::new(0));
    let wait = lock
        .enter(
            || unreachable!(),
            || {
                let w = lock
                    .enter(|| WakeCount(wakes.clone()), || unreachable!())
                    .err()
                    .unwrap();
                assert_eq!(w.commit_park(), Park::Sleep);
                w
            },
        )
        .ok()
        .unwrap();
    if wakes.load(Relaxed) != 1 {
        return Err(12);
    }
    let side = files[&rx];
    let first = wait
        .resume(|| pair.receive::<false>(side, 2, 0, true, true).0.unwrap())
        .ok()
        .unwrap()
        .map_err(|e| e.0)?;
    let last = pair
        .receive::<false>(side, 6, 0, true, true)
        .0
        .unwrap()
        .map_err(|e| e.0)?;
    if first.data != b"tr"
        || first.rights != Some(tid)
        || last.data != b"ames"
        || last.rights.is_some()
        || pair.readable_bytes(side) != 0
    {
        return Err(13);
    }
    if files.remove(&tx) != Some(0) || files.available(0, 64) != Some(tx) {
        return Err(14);
    }
    let mut pipe = PipeData::default();
    let reader = pipe.open(0, true).map_err(|e| e.0)?;
    pipe.open(1, true).map_err(|e| e.0)?;
    let mut room = pipe.reserve_write(8, false).map_err(|e| e.0)?;
    pipe.commit_write(&mut room, black_box(b"tty"))
        .map_err(|e| e.0)?;
    pipe.close(false, true);
    if !pipe.open_ready(reader.read, reader.waiting.unwrap())
        || room != 0
        || pipe.poll(true, false, reader.initial_write_epoch, 1) != 17
        || pipe.read(8).map_err(|e| e.0)? != b"tty"
        || !pipe.eof()
    {
        return Err(19);
    }
    pipe.close(true, false);
    periodic_event()?;
    signals()?;
    let mut tty = Terminal::default();
    let (n, signals, status) = tty.master_input(black_box(b"ab\x7fc\r")).map_err(|e| e.0)?;
    if n != 5
        || !signals.is_empty()
        || status != 0
        || tty.read(8).map_err(|e| e.0)? != b"ac\n"
        || tty.master_data(16, true, false).map_err(|e| e.0)? != b"\0ab\x08 \x08c\r\n"
    {
        return Err(18);
    }
    #[cfg(target_arch = "x86_64")]
    tls()?;
    Ok(())
}

fn signals() -> Result<(), u32> {
    use core::sync::atomic::AtomicU64;
    use trames_kernel::signal::{Action, ActionTable, Info, Mailbox, PendingQueue, Sighand};
    type SignalQueue = Mailbox<u32, Gate<PendingQueue<u32>>>;
    let private = SignalQueue::default();
    let process = SignalQueue::default();
    let mask = AtomicU64::new(u64::MAX);
    let sig = black_box(34);
    process.push_quiet(
        sig,
        Info {
            sender: 77,
            ..Default::default()
        },
        Some,
    )?;
    process.changed();
    private.publish_mask(|| &process, &mask, 0);
    if process.next(!mask.load(Relaxed)) != Some(sig) {
        return Err(24);
    }
    let info = process.take_for_trace(sig).ok_or(25u32)?;
    process.resume_observed_quiet(sig, info);
    process.changed();
    if process.take_for_trace(sig).is_some()
        || process.dequeue(u64::MAX).map(|(n, d)| (n, d.sender)) != Some((sig, 77))
        || process.bits() != 0
    {
        return Err(26);
    }
    let actions = Sighand::<Gate<ActionTable>>::default();
    let once = Action {
        handler: 0x4000,
        flags: 0x8000_0000,
        mask: 4,
        restorer: 0x1000,
    };
    actions.set(10, once);
    let peer = actions.shared();
    let child = actions.clone();
    private.push_quiet(10, Info::default(), Some)?;
    if peer.claim(10, || private.take(10)).map(|v| v.0) != Some(once)
        || actions.get(10).handler != 0
        || child.get(10) != once
    {
        return Err(27);
    }
    child.set_handler(10, 1);
    if child.exec().get(10)
        != (Action {
            handler: 1,
            ..Action::default()
        })
    {
        return Err(28);
    }
    Ok(())
}

fn periodic_event() -> Result<(), u32> {
    use core::time::Duration;
    use trames_kernel::files::{epoll::WatchState, eventfd::Counter, timerfd::Timer};
    let mut timer = Timer::default();
    let period = Duration::from_nanos(black_box(100));
    timer.replace(period, None).map_err(|e| e.0)?;
    let mut watch = WatchState::new(0x80000001, 29, false);
    if timer.expire(Duration::ZERO) != Some(period) {
        return Err(20);
    }
    let (ready, epoch) = timer.poll(1);
    if watch.observe(ready, epoch) != Some((1, 29))
        || timer.expire(Duration::from_nanos(black_box(310))) != Some(Duration::from_nanos(90))
    {
        return Err(21);
    }
    let (ready, epoch) = timer.poll(1);
    if watch.observe(ready, epoch).is_some() || !timer.rearm() {
        return Err(22);
    }
    let event = Counter::new(0, false);
    event
        .write(&timer.take_ticks().map_err(|e| e.0)?.to_le_bytes())
        .map_err(|e| e.0)?;
    if event.poll(5) != 5 || event.read() != Ok(5) || event.poll(5) != 4 {
        return Err(23);
    }
    Ok(())
}

#[cfg(target_arch = "x86_64")]
fn tls() -> Result<(), u32> {
    use trames_execution::{SyscallEntry, X86_64UserState};
    use trames_kernel::{
        user_access::{Failure, UserMemory},
        x86_64::TlsCall,
    };
    struct Output {
        pending: bool,
        value: Option<u64>,
    }
    impl UserMemory for Output {
        type Fault = ();
        fn load(&mut self, _: u64, _: &mut [u8]) -> Result<(), Failure<()>> {
            unreachable!()
        }
        fn store(&mut self, at: u64, data: &[u8]) -> Result<(), Failure<()>> {
            assert_eq!(at, 4092);
            assert_eq!(data.len(), 8);
            if core::mem::take(&mut self.pending) {
                return Err(Failure::Page(()));
            }
            assert!(self.value.is_none());
            self.value = Some(u64::from_le_bytes(data.try_into().unwrap()));
            Ok(())
        }
    }
    let mut state = X86_64UserState::default();
    let mut output = Output {
        pending: true,
        value: None,
    };
    for (cmd, arg) in [(0x1002, black_box(0x1234)), (0x1003, 4092)] {
        let mut call = TlsCall::new(SyscallEntry::new(158, [cmd, arg, 0, 0, 0, 0], 0, 2)).unwrap();
        if cmd == 0x1003 {
            if call.progress(&mut state, &mut output) != Err(Failure::Page(())) {
                return Err(17);
            }
            state.fs_base = black_box(0);
        }
        if call.progress(&mut state, &mut output) != Ok(0) {
            return Err(15);
        }
    }
    if output.value != Some(0x1234) {
        return Err(16);
    }
    Ok(())
}
