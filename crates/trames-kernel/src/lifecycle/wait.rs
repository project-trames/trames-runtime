// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux child state and wait selection. The caller holds the child and
//! family transaction until selection and consumption have both finished.
pub mod call;
pub mod exit;
pub mod output;
use super::{
    members::{Iter, Members},
    parents::Parentage,
};
use crate::files::pid::descriptor::WaitKey;
use alloc::sync::Arc;

/// The wait class follows the requested signal, even if the parent's later
/// exec makes Linux substitute SIGCHLD for the delivered notification.
#[derive(Clone, Copy)]
pub struct ExitSignal {
    signo: u32,
    external_parent: bool,
    parent_image: u64,
}
impl ExitSignal {
    pub fn new(signo: u32, parent_image: u64) -> Self {
        Self {
            signo,
            external_parent: false,
            parent_image,
        }
    }
    /// A supervisor outside the PID namespace consumes the group status.
    /// CLONE_PARENT copies this relationship. Ordinary forks and adoption
    /// by an in-namespace reaper get their own guest wait policy.
    pub fn external() -> Self {
        Self {
            external_parent: true,
            ..Self::default()
        }
    }
    fn delivered(self, parent_image: u64) -> u32 {
        if self.signo != 17 && self.parent_image != parent_image {
            17
        } else {
            self.signo
        }
    }
}
impl Default for ExitSignal {
    fn default() -> Self {
        Self::new(17, 0)
    }
}

#[derive(Default)]
pub struct Record {
    pub owner: Option<Arc<Parentage>>,
    pub exit_signal: ExitSignal,
    pub id: u32,
    pub pidfd_key: Option<WaitKey>,
    pub group: u32,
    pub event: Option<i32>,
    pub trap: Option<i32>,
    pub traced_by_parent: bool,
    pub observer_only: bool,
    pub thread_source: bool,
    pub stopped: bool,
    pub exited: bool,
    pub reaped: bool,
}
impl Record {
    pub fn exec(&mut self) -> bool {
        if self.exit_signal.signo == 17 {
            return false;
        }
        self.exit_signal = ExitSignal::default();
        true
    }
    pub fn transfer_owner(&self, old: u32, new: u32) -> bool {
        let Some(owner) = &self.owner else {
            return false;
        };
        if self.observer_only || self.reaped || owner.parent_thread() != old {
            return false;
        }
        owner.set_parent_thread(new);
        true
    }
    pub fn publish(&mut self, status: Option<i32>, exited: bool) -> bool {
        // A consumed exit belongs to this original child, never a later
        // projection refresh or a process that happens to reuse its PID.
        if self.reaped || self.exited {
            return false;
        }
        let stopped = !exited && status.is_some_and(|s| s != 0xffff);
        if status.is_some() && !exited && self.stopped == stopped {
            return false;
        }
        if exited {
            self.trap = None;
        }
        self.stopped = stopped;
        self.event = status;
        self.exited = exited;
        true
    }
    pub fn finish(&mut self, status: i32, parent: Option<(bool, u64)>) -> u32 {
        self.exited = true;
        self.stopped = false;
        self.event = Some(status);
        self.trap = None;
        let signo = parent.map_or(self.exit_signal.signo, |(_, image)| {
            self.exit_signal.delivered(image)
        });
        let auto_reap = self.thread_source
            || self.exit_signal.external_parent
            || !self.traced_by_parent && signo == 17 && parent.is_some_and(|(auto, _)| auto);

        if auto_reap {
            self.reaped = true;
            self.event = None;
        }
        signo
    }
    pub fn trace_event(&mut self, signal: Option<i32>) -> bool {
        if !self.traced_by_parent || self.exited || self.reaped {
            return false;
        }
        self.trap = signal.map(|s| (s << 8) | 0x7f);
        true
    }
}
pub struct Event {
    pub code: i32,
    pub status: i32,
    pub consumed: bool,
}
impl Event {
    pub fn siginfo(&self, local: u32, uid: u32) -> [u32; 6] {
        let value = match self.code {
            1 | 4 | 5 => self.status >> 8,
            6 => 18,
            _ => self.status & 127,
        };
        [17, 0, self.code as u32, local, uid, value as u32]
    }
}

const WNOTHREAD: u64 = 0x2000_0000;
const WALL: u64 = 0x4000_0000;
const WCLONE: u64 = 0x8000_0000;

/// Accepted ABI, retained with the sleeping task rather than replayed by an owner.
#[derive(Clone, Copy, Debug)]
pub struct Wait {
    pub(crate) caller: u32,
    pub(crate) pidfd_target: Option<(u32, WaitKey)>,
    pub(crate) nonblocking_pidfd: bool,
    pub number: u32,
    pub args: [u64; 6],
}
impl Wait {
    /// Resolve P_PIDFD once, after argument validation. The callback returns
    /// a stable global identity visible in the caller's namespace and O_NONBLOCK.
    pub fn parse(
        caller: u32,
        number: u32,
        args: [u64; 6],
        resolve: impl FnOnce(u32) -> Result<(u32, WaitKey, bool), u32>,
    ) -> Result<Self, u32> {
        let mut pidfd = (None, false);
        match number {
            260 => {
                if args[2] as u32 & !(11 | (WNOTHREAD | WALL | WCLONE) as u32) != 0 {
                    return Err(22);
                }
            }
            95 => {
                let which = args[0] as u32;
                let id = args[1] as i32;
                let options = args[3] as u32;
                if options & !(15 | 0x01000000 | (WNOTHREAD | WALL | WCLONE) as u32) != 0
                    || options & 14 == 0
                    || which > 3
                    || which != 0 && id < 0
                    || which == 1 && id == 0
                {
                    return Err(22);
                }
                if which == 3 {
                    let (id, key, nonblocking) = resolve(id as u32)?;
                    pidfd = (Some((id, key)), nonblocking);
                }
            }
            _ => return Err(38),
        };
        Ok(Self {
            caller,
            pidfd_target: pidfd.0,
            nonblocking_pidfd: pidfd.1,
            number,
            args,
        })
    }
    /// Narrow the parent index before acquiring any child guard. Keep
    /// matches() authoritative for ownership, namespaces and pidfd identity.
    pub fn candidates<'a, T>(
        &self,
        members: &'a Members<T>,
        global: impl FnOnce(u32) -> Option<u32>,
    ) -> Iter<'a, T> {
        let range = match (self.number, self.args[0] as u32) {
            (260, pid) if pid as i32 > 0 => global(pid).map(|id| members.for_pid(id)),
            (95, 1) => global(self.args[1] as u32).map(|id| members.for_pid(id)),
            (95, 3) => self.pidfd_target.map(|(id, _)| members.for_pid(id)),
            _ => Some(members.iter()),
        };
        range.unwrap_or_else(Iter::empty)
    }

    fn options(&self) -> u64 {
        if self.number == 260 {
            self.args[2] as u32 as u64 | 4
        } else {
            self.args[3] as u32 as u64
        }
    }
    pub fn event_code(&self, state: &Record) -> Option<i32> {
        if state.trap.is_some() && (self.number == 260 || self.options() & 2 != 0) {
            return Some(4); // CLD_TRAPPED
        }
        let status = state.event?;
        let options = self.options();
        if state.exited && options & 4 != 0 {
            Some(if status & 127 == 0 { 1 } else { 2 })
        } else if !state.exited && status == 0xffff && options & 8 != 0 {
            Some(6)
        } else if !state.exited && status != 0xffff && options & 2 != 0 {
            Some(5)
        } else {
            None
        }
    }
    pub fn matches(&self, child: &Record, local: impl Fn(u32) -> u32, group: u32) -> bool {
        // An exited group can no longer generate stop or continue events.
        let options = self.options();
        if child.reaped
            || child.exited && options & 4 == 0
            || options & WNOTHREAD != 0
                && !child
                    .owner
                    .as_ref()
                    .is_some_and(|owner| owner.parent_thread() == self.caller)
            || !child.traced_by_parent
                && options & WALL == 0
                && (options & WCLONE != 0) != (child.exit_signal.signo != 17)
        {
            return false;
        }
        if self.number == 260 {
            let target = self.args[0] as i32;
            target == -1
                || target == 0 && child.group == group
                || target < -1 && local(child.group) == target.unsigned_abs()
                || target > 0 && local(child.id) == target as u32
        } else {
            match self.args[0] as u32 {
                0 => true,
                1 => local(child.id) == self.args[1] as u32,
                3 => self
                    .pidfd_target
                    .is_some_and(|(id, key)| child.id == id && child.pidfd_key == Some(key)),
                _ if self.args[1] as u32 == 0 => child.group == group,
                _ => local(child.group) == self.args[1] as u32,
            }
        }
    }
    /// Consume an event on a matching record before any faultable copyout.
    pub fn select(&self, state: &mut Record) -> Option<Event> {
        let code = self.event_code(state)?;
        let slot = if code == 4 {
            &mut state.trap
        } else {
            &mut state.event
        };
        let status = (*slot)?;
        let consumed = self.options() & 0x01000000 == 0;
        if consumed {
            *slot = None;
            state.reaped = state.exited;
        }
        Some(Event {
            code,
            status,
            consumed,
        })
    }
    pub fn unavailable(&self, found: bool) -> Result<Option<u64>, u32> {
        if !found {
            Err(10)
        } else if self.options() & 1 != 0 {
            Ok(Some(0))
        } else if self.nonblocking_pidfd {
            Err(11)
        } else {
            Ok(None)
        }
    }
}
