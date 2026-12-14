// SPDX-License-Identifier: GPL-3.0-or-later
//! Single-vCPU SIGCHLD and SIGPIPE delivery. Only the coalesced notice and old
//! suspend mask survive a park. Signal frames live on user stacks.
use super::*;
use crate::{schedule::Vectors, Frame};
use trames_execution::Aarch64State;
use trames_kernel::{
    signal::{aarch64::Restore, Info, Sighand, SignalFrame, Wait},
    sync::guest::Gate,
};

const PIPE: u64 = 1 << 12;
const CHLD: u64 = 1 << 16;
type Table = Gate<Active, ActionTable>;

#[derive(Default)]
pub(super) struct Signals {
    actions: Option<Sighand<Table>>,
    pending: Option<Info>,
    pipe: Option<Info>,
    suspended: Option<u64>,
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
    pub(super) fn fork(&self) -> Self {
        Self {
            actions: self.actions.clone(),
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
        if signal == 13 && next.is_some_and(|a| a.handler == 1) {
            self.pipe = None
        }
        if signal == 17 && next.is_some_and(|a| a.handler <= 1) {
            self.pending = None
        }
        prev
    }
    pub(super) fn unblock(&mut self, mask: u64) {
        if mask & CHLD == 0 && self.pending.is_some() && self.table().get(17).handler <= 1 {
            self.pending = None;
        }
    }
    pub(super) fn pending(&self) -> u64 {
        u64::from(self.pending.is_some()) * CHLD | u64::from(self.pipe.is_some()) * PIPE
    }
}

pub fn broken_pipe() {
    let sender = schedule::current().tgid;
    let uid = super::ids()[0];
    schedule::with_state(|task| {
        if task.signals.table().get(13).handler != 1 {
            task.signals.pipe.get_or_insert(Info {
                sender,
                uid,
                ..Default::default()
            });
        }
    })
}

pub fn restart() -> bool {
    schedule::with_state(|task| task.signals.table().get(17).flags & 0x10000000 != 0)
}

pub fn interruptible() -> bool {
    schedule::with_state(|task| task.ready())
}
pub fn poll_mask(mask: u64) -> u64 {
    schedule::with_state(|task| core::mem::replace(&mut task.mask, mask))
}
pub fn restore_on_return(mask: u64) {
    schedule::with_state(|task| task.signals.suspended = Some(mask))
}

impl State {
    pub fn notice(&mut self, sender: u32, uid: u32, status: u8, failure: bool) -> (bool, bool) {
        let action = self.signals.table().get(17);
        if action.handler > 1 || self.mask & CHLD != 0 && action.handler != 1 {
            self.signals.pending.get_or_insert(Info {
                sender,
                uid,
                status: status.into(),
                code: if failure { 2 } else { 1 },
                ..Default::default()
            });
        }
        (
            action.auto_reap(),
            self.signals.suspended.is_some() && self.ready(),
        )
    }
    pub fn ready(&self) -> bool {
        let ready = self.signals.pending() & !self.mask;
        ready & PIPE != 0
            || ready & CHLD != 0
                && self
                    .signals
                    .actions
                    .as_ref()
                    .is_some_and(|a| a.get(17).handler > 1)
    }
}

pub fn suspend(args: [u64; 6]) -> Result<bool, u32> {
    let Wait::Suspend { mask } = Wait::<()>::parse(
        133,
        args,
        |at| {
            let mut bytes = [0; 8];
            memory::read(at, &mut bytes)?;
            Ok(u64::from_le_bytes(bytes))
        },
        |_| unreachable!(),
        |_| unreachable!(),
    )?
    else {
        unreachable!()
    };
    Ok(schedule::with_state(|task| {
        task.signals.suspended = Some(core::mem::replace(&mut task.mask, mask));
        task.ready()
    }))
}

pub fn boundary(frame: &mut Frame, image: *mut Vectors, restore: bool) -> Result<(), u8> {
    if !restore && !schedule::with_state(|task| task.ready()) {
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
        let (number, info) = if signal.mask & PIPE == 0 && s.pipe.is_some() {
            (13, s.pipe.take()?)
        } else if signal.mask & CHLD == 0 {
            (17, s.pending.take()?)
        } else {
            return None;
        };
        Some((number, info, s.suspended.take()))
    });
    if let Some((number, info, suspended)) = selected {
        let action = signal.actions.get(number as usize);
        if number == 13 && action.handler == 0 {
            return Err(13);
        }
        if action.handler > 1 {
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
    Ok(())
}
