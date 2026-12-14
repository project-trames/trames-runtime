// SPDX-License-Identifier: GPL-3.0-or-later
//! Two threads of one address space, one CPU. A scheduling decision is
//! consumed only after dispatch returns and its stack has unwound.
use super::{arena, finish, futex, Frame, PREEMPT};
use core::{
    arch::asm,
    mem::MaybeUninit,
    sync::atomic::{AtomicU32, Ordering::Relaxed},
};
use trames_execution::X86_64FpState;
use trames_kernel::{identity::TaskIds, placement::assign_into, sync::guest::SpinLock};

const FS_BASE: u32 = 0xc0000100;
static CURRENT: AtomicU32 = AtomicU32::new(1);
static PEER: SpinLock<Peer> = SpinLock::new(Peer::New);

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

enum Peer {
    New,
    Saved(Context),
    Exited,
}

impl Context {
    fn second() -> Self {
        Self {
            tid: 2,
            frame: Frame {
                rip: super::image::ENTRY.load(Relaxed),
                cs: 35,
                flags: 0x202,
                rsp: 0x1d0000,
                ss: 27,
                ..Frame::default()
            },
            fs: 0x1c0000,
            fp: MaybeUninit::new(X86_64FpState::default()),
        }
    }
}

#[cfg(not(kernel_simd))]
unsafe extern "C" {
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
        let mut peer = PEER.try_lock(&PREEMPT, 0).unwrap();
        core::mem::replace(&mut *peer, Peer::Exited)
    };
    let mut next = match other {
        Peer::New => Context::second(),
        Peer::Saved(saved) => saved,
        Peer::Exited if action == Action::Exit => {
            assert!(futex::idle() && !arena::UNDER_GATE.load(Relaxed) && arena::remaining() != 0);
            finish(0x4d340001)
        }
        Peer::Exited if action == Action::Park => finish(0xbad6),
        Peer::Exited => return,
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
        let (low, high): (u32, u32);
        asm!("rdmsr", in("ecx") FS_BASE, out("eax") low, out("edx") high, options(nostack));
        saved.fs = u64::from(low) | (u64::from(high) << 32);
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
        *PEER.try_lock(&PREEMPT, 0).unwrap() = Peer::Saved(saved);
    }
    CURRENT.store(next.tid, Relaxed);
    assert!(!PREEMPT.disabled());
}
