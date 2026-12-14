// SPDX-License-Identifier: GPL-3.0-or-later
//! Publish the same wait identity to a child record and every independent
//! open. A zombie can survive reuse of its former execution slot.
use super::*;
use crate::files::pidfd::{self, Target, THREAD};
use alloc::rc::Rc;
use trames_kernel::files::status::O_NONBLOCK;

impl Child {
    pub(super) fn observer(&mut self) -> Rc<Target> {
        let id = self.record.id;
        let target = self
            .pidfd
            .get_or_insert_with(|| Target::new(id, id, self.record.exited));
        self.record.pidfd_key = Some(target.identity.key);
        target.clone()
    }
    pub(super) fn publish(&self) {
        if let Some(target) = &self.pidfd {
            target.publish(self.record.reaped);
        }
    }
}

pub fn open(a: [u64; 6]) -> Result<u64, u32> {
    let id = a[0] as u32;
    let flags = a[1] as u32;
    if id as i32 <= 0 || flags & !(THREAD | O_NONBLOCK) != 0 {
        return Err(22);
    }
    let mut family = FAMILY.0.borrow_mut();
    let target = if let Some(child) = family
        .children
        .iter_mut()
        .flatten()
        .find(|c| c.record.id == id)
    {
        child.observer()
    } else {
        let slot = registration::live(id)?;
        if id != 1 && flags & THREAD == 0 {
            return Err(2);
        }
        family.threads[slot]
            .get_or_insert_with(|| Target::new(id, super::task_pid(slot), false))
            .clone()
    };
    drop(family);
    let fd = pidfd::available()?;
    pidfd::install(fd, target, flags);
    Ok(fd.into())
}

pub fn getfd(a: [u64; 6]) -> Result<u64, u32> {
    if a[2] as u32 != 0 {
        return Err(22);
    }
    let (target, _) = pidfd::resolve(a[0] as u32)?;
    if target.identity.exited() {
        return Err(3);
    }
    let slot = registration::live(target.identity.pid)?;
    if target.tgid != current().tgid {
        super::super::target(target.identity.pid, process::inspect)??;
    }
    pidfd::copy(slot, a[1] as u32)
}

pub(in crate::schedule) fn retire(task: Key) {
    if let Some(target) = FAMILY.0.borrow_mut().threads[task.slot].take() {
        // Nonleader threads have no waitable zombie in this profile.
        if task.tid != 1 {
            target.publish(true)
        }
    }
}

pub(in crate::schedule) struct Birth {
    at: u64,
    fd: u32,
}
impl Birth {
    pub(in crate::schedule) fn prepare(address: Option<u64>) -> Result<Option<Self>, u32> {
        let Some(at) = address else { return Ok(None) };
        let fd = pidfd::available()?;
        memory::check_store(at, 4)?;
        Ok(Some(Self { at, fd }))
    }
    fn install(self, target: Rc<Target>, flags: u32) {
        // Parent mappings are unchanged since check_store. Fork eagerly
        // copied the private pages and the parent table, with no handoff.
        memory::store(self.at, &self.fd.to_le_bytes()).unwrap();
        pidfd::install(self.fd, target, flags);
    }
    pub(super) fn process(self, child: &mut Child) {
        self.install(child.observer(), 0)
    }
    pub(in crate::schedule) fn thread(self, task: Key) {
        let target = Target::new(task.tid, current().tgid, false);
        FAMILY.0.borrow_mut().threads[task.slot] = Some(target.clone());
        self.install(target, THREAD)
    }
}
