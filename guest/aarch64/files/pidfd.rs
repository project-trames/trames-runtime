// SPDX-License-Identifier: GPL-3.0-or-later
//! Pidfds hold a wait identity, never a task slot or a remote table.
//! Only the single-vCPU launch owns these references.
use super::*;
use trames_kernel::{
    signal::send::{PidScope, SendInput},
    user_access::{Failure, UserMemory},
};

use trames_kernel::files::{
    pid::descriptor::{Descriptor, WaitKey},
    status::O_NONBLOCK,
};

pub const THREAD: u32 = 0x80;
pub struct Target {
    pub identity: Descriptor,
    pub tgid: u32,
    pub(super) notify: Rc<event::Notify>,
}
impl Target {
    pub fn new(tid: u32, tgid: u32, exited: bool) -> Rc<Self> {
        Rc::new(Self {
            identity: Descriptor::new(tid, WaitKey::fresh(), exited, false),
            tgid,
            notify: Default::default(),
        })
    }
    pub fn publish(&self, reaped: bool) {
        if self.identity.publish(reaped) {
            self.notify.wake()
        }
    }
    pub(super) fn stat(&self) -> [u8; 128] {
        let mut out = event::stat();
        out[..8].copy_from_slice(&10u64.to_le_bytes());
        out[8..16].copy_from_slice(&u64::from(self.identity.pid).to_le_bytes());
        out[16..20].copy_from_slice(&0o700u32.to_le_bytes());
        out
    }
}
pub(super) struct Handle(pub(super) Rc<Target>);
impl Drop for Handle {
    fn drop(&mut self) {
        self.0.notify.wake()
    }
}
pub fn resolve(fd: u32) -> Result<(Rc<Target>, u32), u32> {
    let owner = FILES.0.borrow();
    let slot = owner.as_ref().unwrap().slot(fd)?;
    let Object::Pid(h) = &slot.open.object else {
        return Err(9);
    };
    Ok((h.0.clone(), slot.open.flags.get()))
}
pub fn wait(fd: u32) -> Result<(u32, WaitKey, bool), u32> {
    let (p, flags) = resolve(fd)?;
    Ok((p.identity.pid, p.identity.key, flags & O_NONBLOCK != 0))
}

// There is no switch or sibling access between selection and insertion.
// The child copies the parent table before the new slot is published.
pub fn available() -> Result<u32, u32> {
    crate::files::sysctl::admit(1)?;
    if crate::arena::metadata_room() < 8192 {
        return Err(12);
    }
    FILES
        .0
        .borrow()
        .as_ref()
        .unwrap()
        .table
        .available(0, process::nofile())
        .ok_or(24)
}
pub fn install(fd: u32, target: Rc<Target>, flags: u32) {
    let slot = Slot::new(Object::Pid(Handle(target)), flags | 2 | O_CLOEXEC);
    FILES
        .0
        .borrow_mut()
        .as_mut()
        .unwrap()
        .table
        .insert(fd, slot);
}
pub fn copy(task: usize, fd: u32) -> ResultCode {
    if crate::arena::metadata_room() < 8192 {
        return Err(12);
    }
    let mut owner = FILES.0.borrow_mut();
    let table = &mut owner.as_mut().unwrap().table;
    let copy = table
        .member(task)
        .get(&fd)
        .ok_or(9u32)?
        .copy_with(true.into());
    let number = table.available(0, process::nofile()).ok_or(24u32)?;
    table.insert(number, copy);
    Ok(number.into())
}

struct Input<'a>(&'a Root);
impl UserMemory for Input<'_> {
    type Fault = memory::FileFrame;
    fn load(&mut self, at: u64, out: &mut [u8]) -> Result<(), Failure<Self::Fault>> {
        if let Some(page) = vectors::pending_range(self.0, at, out.len(), false) {
            return Err(Failure::Page(page));
        }
        memory::read(at, out).map_err(Failure::Error)
    }
    fn store(&mut self, _: u64, _: &[u8]) -> Result<(), Failure<Self::Fault>> {
        unreachable!()
    }
}

// A shared-table dup3 during page-in must not retarget the operation.
pub(super) struct Signal {
    open: Rc<Description>,
    scope: PidScope,
    sig: u32,
    input: SendInput,
}
impl Signal {
    pub(super) fn new(files: &Files, a: [u64; 6]) -> Result<Self, u32> {
        let scope = PidScope::parse(a[3])?;
        let open = &files.slot(a[0] as u32)?.open;
        if !matches!(open.object, Object::Pid(_)) {
            return Err(9);
        }
        Ok(Self {
            open: open.clone(),
            scope,
            sig: a[1] as u32,
            input: SendInput::new(424, a),
        })
    }
    pub(super) fn run(&mut self, root: &Root) -> wait::Progress {
        let user = match self.input.progress(&mut Input(root)) {
            Err(Failure::Page(frame)) => return wait::Progress::Page(frame),
            Err(Failure::Error(e)) => return wait::Progress::Ready(Err(e)),
            Ok(user) => user,
        };
        let Object::Pid(handle) = &self.open.object else {
            unreachable!()
        };
        wait::Progress::Ready(crate::schedule::family::pid_signal(
            &handle.0,
            self.scope,
            self.open.flags.get() & THREAD != 0,
            self.sig,
            user,
        ))
    }
}
