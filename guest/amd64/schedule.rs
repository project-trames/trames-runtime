// SPDX-License-Identifier: GPL-3.0-or-later
//! Two threads of one address space, one CPU. A scheduling decision is
//! consumed only after dispatch returns and its stack has unwound.
use super::{arena, finish, futex, Frame, PREEMPT};
use core::{
    arch::asm,
    mem::MaybeUninit,
    sync::atomic::{AtomicU32, Ordering::Relaxed},
};
use trames_execution::{CloneRegisters, GuestAbi, SyscallEntry, X86_64Abi, X86_64FpState};
use trames_kernel::{
    clone::{CloneFor, CLONE_SETTLS},
    identity::Ids,
};
use trames_kernel::{identity::TaskIds, placement::assign_into, sync::guest::SpinLock};

const FS_BASE: u32 = 0xc0000100;
static CURRENT: AtomicU32 = AtomicU32::new(1);
static QUEUE: SpinLock<Option<Queue>> = SpinLock::new(None);

pub fn current() -> TaskIds {
    TaskIds {
        tgid: 1,
        tid: CURRENT.load(Relaxed),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum Action {
    Return = 0,
    Yield = 1,
    Exit = 2,
    Park = 3,
}

struct Context {
    tid: u32,
    frame: Frame,
    fs: u64,
    // FXSAVE does not define every padding byte. Only hardware consumes it.
    fp: MaybeUninit<X86_64FpState>,
}

#[derive(Default)]
struct Queue {
    ids: Ids,
    peer: Option<Context>,
}

impl CloneRegisters for Context {
    type Abi = X86_64Abi;
    fn child_return_zero(&mut self) {
        self.frame.rax = 0;
    }
    fn set_child_stack(&mut self, stack: u64) {
        self.frame.rsp = stack;
    }
    fn set_child_tls(&mut self, tls: u64) {
        self.fs = tls;
    }
}

pub fn clone_thread(
    entry: SyscallEntry<X86_64Abi>,
    frame: &Frame,
    _image: *const MaybeUninit<X86_64FpState>,
) -> Result<u64, u32> {
    let request = CloneFor::decode(entry, |_, _| Err(14)).ok_or(38u32)??;
    let args = request.arguments;
    let plan = request.admit(|| true, || current().tgid == 1, || false)?;
    // This boot profile has one shared VM, filesystem and descriptor set.
    // Only offer the forms whose side effects are implemented here.
    use trames_kernel::credentials::namespace::transition::{FILES, FS, SIGHAND, THREAD, VM};
    const SHARED_THREAD: u64 = VM | FS | FILES | SIGHAND | THREAD;
    if !plan.threaded || args.flags & !CLONE_SETTLS != SHARED_THREAD {
        return Err(38);
    }
    if args.stack >= X86_64Abi::ADDRESS_LIMIT {
        return Err(22);
    }
    let mut child = Context {
        tid: 0,
        frame: *frame,
        fs: read_fs(),
        fp: MaybeUninit::uninit(),
    };
    plan.start.apply(&mut child);
    // SAFETY: syscall entry owns either the live FP registers (integer
    // build) or the aligned saved user image. Never clone Rust's XMM state.
    unsafe {
        #[cfg(not(kernel_simd))]
        snapshot_fp(child.fp.as_mut_ptr());
        #[cfg(kernel_simd)]
        {
            child.fp = _image.read();
        }
    }
    let mut owner = QUEUE.try_lock(&PREEMPT, 0).unwrap();
    let queue = owner.get_or_insert_with(Queue::default);
    if queue.peer.is_some() {
        return Err(11);
    }
    let tid = queue.ids.allocate().ok_or(11u32)?;
    child.tid = tid;
    queue.peer = Some(child);
    Ok(u64::from(tid))
}

fn read_fs() -> u64 {
    let (low, high): (u32, u32);
    // SAFETY: CPL0, long mode. User FS is live on this vCPU.
    unsafe { asm!("rdmsr", in("ecx") FS_BASE, out("eax") low, out("edx") high, options(nostack)) }
    u64::from(low) | (u64::from(high) << 32)
}

#[cfg(not(kernel_simd))]
unsafe extern "C" {
    fn snapshot_fp(image: *mut X86_64FpState);
    fn switch_fp(old: *mut X86_64FpState, new: *const X86_64FpState);
}

#[no_mangle]
extern "C" fn switch_task(
    action: Action,
    frame: &mut Frame,
    _image: *mut MaybeUninit<X86_64FpState>,
) {
    assert!(action != Action::Return && !PREEMPT.disabled());
    if futex::peer_blocked() {
        // The only runnable task may yield, but cannot resume the waiter.
        assert!(action == Action::Yield);
        return;
    }
    let other = {
        let mut owner = QUEUE.try_lock(&PREEMPT, 0).unwrap();
        owner.as_mut().and_then(|queue| queue.peer.take())
    };
    let mut next = match other {
        Some(saved) => saved,
        None if action == Action::Exit => {
            assert!(futex::idle() && !arena::UNDER_GATE.load(Relaxed) && arena::remaining() != 0);
            finish(0x4d340001)
        }
        None if action == Action::Park => finish(0xbad6),
        None => return,
    };
    futex::resume(next.tid, &mut next.frame);
    let tid = CURRENT.load(Relaxed);
    let queue = [(next.tid, 1), (tid, 1)];
    let count = if action == Action::Yield { 2 } else { 1 };
    let mut slot = [(0, 0)];
    assert!(assign_into(queue[..count].iter().copied(), 1, &mut slot) == [(next.tid, 0)]);
    assert!(next.tid != tid && next.frame.cs == 35 && next.frame.ss == 27);
    assert!((0x180000..0x190000).contains(&next.frame.rip));
    assert!(next.frame.rsp < 1 << 47 && next.frame.flags & 0x37000 == 0);

    let mut saved = Context {
        tid,
        frame: *frame,
        fs: 0,
        fp: MaybeUninit::uninit(),
    };
    // SAFETY: no other CPU or asynchronous switch. Only the trusted bootstrap
    // or a previous switch supplies FS and the aligned, private FP image.
    unsafe {
        saved.fs = read_fs();
        asm!("wrmsr", in("ecx") FS_BASE, in("eax") next.fs as u32,
             in("edx") (next.fs >> 32) as u32, options(nostack));
        #[cfg(not(kernel_simd))]
        switch_fp(saved.fp.as_mut_ptr(), next.fp.as_ptr());
        #[cfg(kernel_simd)]
        {
            // Replace the *entry* image. Live vectors here belong to Rust.
            saved.fp = _image.read();
            _image.write(next.fp);
        }
    }
    *frame = next.frame;
    if action != Action::Exit {
        QUEUE.try_lock(&PREEMPT, 0).unwrap().as_mut().unwrap().peer = Some(saved);
    }
    CURRENT.store(next.tid, Relaxed);
    assert!(!PREEMPT.disabled());
}
