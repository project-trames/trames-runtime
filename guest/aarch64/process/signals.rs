// SPDX-License-Identifier: GPL-3.0-or-later
//! Single-vCPU signal inboxes. Frames live on user stacks, never on the
//! scheduling stack. All dequeue and disposition changes happen in EL1.
use super::*;
use crate::{schedule::Vectors, Frame};
use trames_execution::Aarch64State;
use trames_kernel::{
    signal::{
        aarch64::Restore, discard_opposing, disposition, Disposition, Info, PendingQueue, Sighand,
        SignalFrame, Wait, WaitOperation,
    },
    sync::guest::Gate,
};

const CHLD: u64 = 1 << 16;
type Table = Gate<Active, ActionTable>;

#[derive(Default)]
pub(super) struct Signals {
    actions: Option<Sighand<Table>>,
    queue: PendingQueue<()>,
    // Only the reading task owns the subscription. The shared descriptor
    // supplies a mask, never a pointer to the task which created it.
    watching: bool,
    generation: u64,
    // Synchronous data/instruction aborts keep their own siginfo even
    // if an asynchronous instance of the same signal is already queued.
    fault: Option<(u32, Info)>,
    suspended: Option<u64>,
    timed: Option<Wait<u64>>,
    depth: u32,
}

impl Signals {
    fn table(&mut self) -> &Sighand<Table> {
        self.actions.get_or_insert_with(Default::default)
    }
    pub(super) fn thread(&mut self) -> Self {
        Self {
            actions: crate::exec::enabled().then(|| self.table().shared()),
            ..Self::default()
        }
    }
    pub(super) fn fork(&self, clear: bool) -> Self {
        Self {
            // CLONE_CLEAR_SIGHAND preserves SIG_IGN and the inherited mask.
            actions: if clear {
                self.actions.as_ref().map(Sighand::exec)
            } else {
                self.actions.clone()
            },
            depth: self.depth,
            ..Self::default()
        }
    }
    pub(super) fn exec(&mut self) {
        self.actions = self.actions.as_ref().map(Sighand::exec);
        self.depth = 0;
    }
    pub(super) fn action(&mut self, signal: usize, next: Option<Action>) -> Action {
        let prev = self.table().exchange(signal, next, |_| {});
        if next.is_some_and(|a| disposition(signal as u32, a) == Disposition::Ignore) {
            self.queue.discard(signal as u32);
        }
        prev
    }
    pub(super) fn unblock(&mut self, mask: u64) {
        let mut bits = self.pending() & !mask;
        while bits != 0 {
            let number = bits.trailing_zeros() + 1;
            if disposition(number, self.table().get(number as usize)) == Disposition::Ignore {
                self.queue.discard(number);
            }
            bits &= bits - 1;
        }
    }
    pub(super) fn pending(&self) -> u64 {
        self.queue.bits()
    }
    fn next(&self, mask: u64) -> Option<u32> {
        let mut ready = self.pending() & !mask;
        if ready & (1 << 8) != 0 {
            return Some(9);
        }
        while let Some(sig) = self.queue.next(ready) {
            if disposition(sig, self.actions.as_ref().unwrap().get(sig as usize))
                != Disposition::Ignore
            {
                return Some(sig);
            }
            ready &= !(1 << (sig - 1));
        }
        None
    }
}

pub fn signalfd_wait(on: bool) {
    schedule::with_state(|task| task.signals.watching = on)
}
pub fn signalfd_events(mask: u64) -> (bool, u64) {
    schedule::with_state(|task| {
        let s = &task.signals;
        (s.pending() & mask != 0, s.generation)
    })
}
pub fn signalfd_count(mask: u64) -> usize {
    schedule::with_state(|task| task.signals.queue.matching_count(mask))
}
pub fn signalfd_read(mask: u64) -> Option<[u8; 128]> {
    schedule::with_state(|task| {
        let queue = &mut task.signals.queue;
        let number = queue.next(mask)?;
        Some(trames_kernel::signal::write_signalfd(
            number,
            *queue.remove(&number)?,
        ))
    })
}

pub fn fault(number: u32, code: i32, address: u64) {
    synchronous(
        number,
        Info {
            code,
            fault: Some(address),
            ..Default::default()
        },
    );
}

pub(super) fn synchronous(number: u32, info: Info) {
    schedule::with_state(|t| t.signals.fault = Some((number, info)));
}

pub fn broken_pipe() {
    let sender = schedule::current().tgid;
    let uid = super::ids()[0];
    schedule::with_state(|task| {
        task.enqueue(
            13,
            Info {
                sender,
                uid,
                ..Default::default()
            },
        )
        .unwrap()
    });
}

pub fn restart() -> bool {
    schedule::with_state(|task| {
        task.signals.next(task.mask).is_some_and(|sig| {
            let action = task.signals.table().get(sig as usize);
            action.flags & 0x10000000 != 0 || disposition(sig, action) == Disposition::Stop
        })
    })
}

pub fn interruptible() -> bool {
    schedule::family::exiting() || schedule::with_state(|task| task.ready())
}
pub fn poll_mask(mask: u64) -> u64 {
    schedule::with_state(|task| core::mem::replace(&mut task.mask, mask))
}
pub fn restore_on_return(mask: u64) {
    schedule::with_state(|task| task.signals.suspended = Some(mask))
}

impl State {
    pub fn sender(&mut self) -> (u32, u32, bool) {
        let id = self.ids.get_or_insert_with(Default::default);
        (
            id.uid,
            id.euid,
            id.has_cap(trames_kernel::credentials::capabilities::KILL),
        )
    }
    pub fn accepts(&self, uid: u32, euid: u32) -> bool {
        let (real, saved) = self.ids.as_ref().map_or((0, 0), |id| (id.uid, id.suid));
        [uid, euid].iter().any(|id| *id == real || *id == saved)
    }
    pub fn job_ignored(&mut self, number: u32) -> bool {
        self.blocked(number) || self.signals.table().get(number as usize).handler == 1
    }
    pub fn blocked(&self, number: u32) -> bool {
        self.mask & (1 << (number - 1)) != 0
    }
    // Synchronous waits accept selected blocked signals without changing
    // the mask used for handlers, signalfd and /proc.
    pub fn waiting_for(&self, number: u32) -> bool {
        matches!(self.signals.timed, Some(Wait::Timed { mask, .. }) if mask & (1 << (number - 1)) != 0)
    }
    pub fn enqueue(&mut self, number: u32, info: Info) -> Result<bool, u32> {
        let action = self.signals.table().get(number as usize);
        discard_opposing(number, |n| self.signals.queue.discard(n));
        if disposition(number, action) != Disposition::Ignore || self.blocked(number) {
            // Bound realtime FIFO storage in the resident boot heap.
            if number >= 32 && self.signals.queue.values().take(16).count() == 16 {
                return Err(11);
            }
            if self.signals.queue.push(number, info)? {
                self.signals.generation = self.signals.generation.wrapping_add(1);
                // A shared mask may have changed in another process.
                // As with Linux's sighand wait queue, recheck the current
                // mask on arrival, without unblocking normal delivery.
                if self.signals.watching || self.waiting_for(number) {
                    return Ok(true);
                }
            }
        }
        Ok(self.ready())
    }
    pub fn notice(&mut self, sender: u32, uid: u32, status: u8, code: i32) -> (bool, bool) {
        let action = self.signals.table().get(17);
        if action.child_notice(code) && (action.handler > 1 || self.mask & CHLD != 0) {
            let wake = self
                .enqueue(
                    17,
                    Info {
                        sender,
                        uid,
                        status: status.into(),
                        code,
                        ..Default::default()
                    },
                )
                .unwrap();
            return (action.auto_reap(), wake);
        }
        (action.auto_reap(), self.ready())
    }
    pub fn ready(&self) -> bool {
        self.signals.next(self.mask).is_some()
    }
}

// Only immutable accepted arguments survive a handoff. No task or queue
// borrow spans user access, timer registration, or a switch of address space.
fn advance(mut call: WaitOperation<u64>) -> Result<Option<u64>, u32> {
    let result = call.progress(
        &mut User,
        |delay| Some(crate::time::after(crate::irq::ticks(), delay)),
        |mask| {
            schedule::with_state(|task| {
                task.signals.suspended = Some(core::mem::replace(&mut task.mask, mask));
            })
        },
        |mask| schedule::with_state(|task| task.signals.queue.dequeue(mask)),
        |pid| pid,
        |deadline| deadline <= crate::irq::ticks(),
    );
    match result {
        Ok(Some(number)) => return Ok(Some(number)),
        Err(Failure::Error(e)) => return Err(e),
        Err(Failure::Page(never)) => match never {},
        Ok(None) => {}
    }
    if interruptible() {
        return Err(4);
    }
    if let Some(request @ Wait::Timed { deadline, .. }) = call.request() {
        schedule::with_state(|task| task.signals.timed = Some(request));
        if let Some(at) = deadline {
            schedule::alarm(at, None);
        }
    }
    Ok(None)
}

pub fn wait_signal(number: u32, args: [u64; 6]) -> Result<Option<u64>, u32> {
    advance(WaitOperation::new(number, args))
}

pub fn resume_signal(frame: &mut Frame) -> bool {
    let Some(request) = schedule::with_state(|task| task.signals.timed.take()) else {
        return true;
    };
    frame.x[0] = match advance(WaitOperation::accepted(request)) {
        Ok(None) => return false,
        Ok(Some(number)) => number,
        Err(e) => 0u64.wrapping_sub(e.into()),
    };
    true
}

pub fn boundary(frame: &mut Frame, image: *mut Vectors, restore: bool) -> Result<(), u8> {
    if !restore {
        schedule::with_state(|task| {
            if let Some(mut resume) = task.rseq.begin_resume(frame.pc, 0) {
                frame.pc = resume.advance(&task.rseq, &mut User).map_err(|_| 11u8)?;
            }
            Ok::<_, u8>(())
        })?;
    }
    if !restore && !schedule::with_state(|task| task.signals.fault.is_some() || task.ready()) {
        return Ok(());
    }
    transfer(frame, image, restore)
}

#[inline(never)]
fn transfer(frame: &mut Frame, image: *mut Vectors, restore: bool) -> Result<(), u8> {
    let fp = Vectors::capture(image);
    let mut state = Aarch64State {
        registers: frame.x,
        sp: frame.sp,
        pc: frame.pc,
        nzcv: frame.state as u32 & 0xf0000000,
        tpidr_el0: frame.tls,
        tpidr2_el0: 0,
        fpcr: fp.fpcr as u32,
        fpsr: fp.fpsr as u32,
        vectors: core::array::from_fn(|i| {
            fp.lanes[2 * i] as u128 | ((fp.lanes[2 * i + 1] as u128) << 64)
        }),
    };
    let mut signal = schedule::with_state(|task| SignalFrame {
        actions: task.signals.table().shared(),
        mask: task.mask,
        frames: task.signals.depth,
        alt_stack: task.alt,
    });
    if restore {
        Restore::<Infallible>::new(frame.sp, None, false, None)
            .resume(
                &mut signal,
                &mut state,
                |at, bytes| User.load(at, bytes),
                |_| {},
            )
            .map_err(|_| 11u8)?;
    }
    let selected = schedule::with_state(|task| {
        let s = &mut task.signals;
        if let Some((number, info)) = s.fault.take() {
            return Some((number, info, None));
        }
        let number = s.next(signal.mask)?;
        let info = *s.queue.remove(&number)?;
        Some((number, info, s.suspended.take()))
    });
    let mut stop = None;
    if let Some((number, info, suspended)) = selected {
        let action = signal.actions.get(number as usize);
        if info.fault.is_some() && (action.handler <= 1 || signal.mask & (1 << (number - 1)) != 0) {
            return Err(number as u8);
        }
        match disposition(number, action) {
            Disposition::Terminate => return Err(number as u8),
            Disposition::Stop => {
                stop = Some(number as u8);
                if let Some(previous) = suspended {
                    signal.mask = previous;
                }
            }
            _ => {}
        }
        if action.handler > 1 {
            schedule::with_state(|task| {
                if let Some(mut resume) = task.rseq.begin_signal(state.pc) {
                    state.pc = resume.advance(&task.rseq, &mut User).map_err(|_| 11u8)?;
                }
                Ok::<_, u8>(())
            })?;
            let mut encoded = signal
                .prepare_sme_restoring(&state, number, info, action, None, suspended)
                .map_err(|_| 11u8)?;
            // Fixed EL0 fallback trampoline is at 0x1d0000.
            encoded
                .copy_out(0x4d0000, memory::store)
                .map_err(|_| 11u8)?;
            encoded.commit(&mut signal, &mut state);
            signal.actions.accept_handler(number, action);
        }
    }
    schedule::with_state(|task| {
        task.mask = signal.mask;
        task.alt = signal.alt_stack;
        task.signals.depth = signal.frames;
    });
    frame.x = state.registers;
    frame.sp = state.sp;
    frame.pc = state.pc;
    // Only NZCV is imported from the user context. EL1 retains control
    // of interrupt masking and exception return mode.
    frame.state = (frame.state & 0x3c0) | u64::from(state.nzcv & 0xf0000000);
    Vectors {
        lanes: core::array::from_fn(|i| (state.vectors[i / 2] >> (64 * (i % 2))) as u64),
        fpcr: state.fpcr.into(),
        fpsr: state.fpsr.into(),
    }
    .apply(image);
    stop.map_or(Ok(()), Err)
}
