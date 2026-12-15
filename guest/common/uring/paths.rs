// SPDX-License-Identifier: GPL-3.0-or-later
//! Capture the submitted directory, open_how and name before any dependent
//! request runs. A lookup may restart, a submitted create/truncate may not.
use super::*;
use alloc::vec::Vec;
use opening::Prepared;
use trames_kernel::files::{
    uring::{resources::Import, UringSqe},
    Errno,
};
use transfer::Step;

enum Pending {
    Lookup,
    Storage(Slot, Option<Reservation<1>>),
    Fifo(Slot, u64),
    Stat(Box<[u8; 256]>),
}
pub(super) struct Path {
    cwd: crate::root::TaskRoot,
    directory: Result<Option<Rc<Description>>, u32>,
    how: Option<OpenHow>,
    bytes: Vec<u8>,
    pending: Pending,
    pub(super) truncated: bool,
}
impl Path {
    pub fn new(files: &Files, s: &UringSqe) -> Self {
        let directory = if s.fd() as u32 == CWD {
            Ok(None)
        } else {
            files.slot(s.fd() as u32).and_then(|slot| {
                if matches!(slot.open.object, Object::Ring(_)) {
                    Err(95)
                } else {
                    Ok(Some(slot.open.clone()))
                }
            })
        };
        Self {
            cwd: files.root.pin_root(files.cwd),
            directory,
            how: None,
            bytes: Vec::new(),
            pending: Pending::Lookup,
            truncated: false,
        }
    }
    pub fn import(
        &mut self,
        s: &UringSqe,
        mut copy: impl FnMut(u64, &mut [u8]) -> Import<()>,
    ) -> Import<()> {
        if self.how.is_none() {
            self.how = s.path_how(
                |f| f,
                |at, len| -> Import<_> {
                    let size = OpenHow::size(len)?;
                    while self.bytes.len() < size {
                        self.fragment(at, size, &mut copy)?;
                    }
                    let how = OpenHow::decode(&self.bytes, |f| f)?;
                    self.bytes.clear();
                    Ok(how)
                },
            )?;
        }
        if !s.empty_stat_path() {
            loop {
                let first = self.bytes.len();
                if first == MAX_PATH {
                    return Err(Errno(36).into());
                }
                self.fragment(s.address(), MAX_PATH.min(first + 128), &mut copy)?;
                if let Some(end) = self.bytes[first..].iter().position(|&b| b == 0) {
                    self.bytes.truncate(first + end);
                    break;
                }
            }
        }
        if !s.path_base(self.how, &self.bytes) {
            self.directory = Ok(None);
        }
        self.directory.as_ref().map_err(|&e| Errno(e))?;
        Ok(())
    }
    fn fragment(
        &mut self,
        base: u64,
        limit: usize,
        copy: &mut impl FnMut(u64, &mut [u8]) -> Import<()>,
    ) -> Import<()> {
        let start = self.bytes.len();
        let at = base.checked_add(start as u64).ok_or(Errno(14))?;
        let end = limit.min(start + 4096 - (at as usize & 4095));
        self.bytes.try_reserve(end - start).map_err(|_| Errno(12))?;
        self.bytes.resize(end, 0);
        if let Err(e) = copy(at, &mut self.bytes[start..]) {
            self.bytes.truncate(start);
            return Err(e);
        }
        Ok(())
    }
    pub fn cancel(&mut self, files: &mut Files, task: usize) {
        if let Pending::Storage(_, ticket) = &mut self.pending {
            if let Some(ticket) = ticket.take() {
                files.table.issuing(task).cancel(ticket);
            }
        }
    }
    pub fn fifo(&self) -> Option<&Description> {
        if let Pending::Fifo(slot, _) = &self.pending {
            Some(&slot.open)
        } else {
            None
        }
    }
    pub fn issue(
        &mut self,
        files: &mut Files,
        ring: &Ring,
        s: &UringSqe,
        reply: Option<ResultCode>,
    ) -> Step {
        if let Some(Err(e)) = reply {
            self.cancel(files, crate::schedule::slot());
            return Step::Ready(Err(e));
        }
        if matches!(self.pending, Pending::Lookup) {
            let result = self.lookup(files, ring, s);
            if files.root.query_needed() {
                return match files.root.submit_query() {
                    Ok(true) => Step::Wait,
                    Ok(false) => Step::Write,
                    Err(e) => Step::Ready(Err(e)),
                };
            }
            return result.unwrap_or_else(|e| Step::Ready(Err(e)));
        }
        match core::mem::replace(&mut self.pending, Pending::Lookup) {
            Pending::Storage(mut slot, ticket) => {
                files.hub.open(&files.root, &mut slot);
                if self.truncated {
                    slot.open.modified();
                }
                let result = if let Some(ticket) = ticket {
                    Ok(files.table.publish(ticket, [slot])[0].into())
                } else {
                    ring.install(s.file_index(), slot)
                };
                Step::Ready(result)
            }
            Pending::Stat(out) => self.output(files, s, out),
            Pending::Fifo(slot, epoch) => self.fifo_step(files, ring, s, slot, epoch),
            Pending::Lookup => unreachable!(),
        }
    }
    fn lookup(&mut self, files: &mut Files, ring: &Ring, s: &UringSqe) -> Result<Step, u32> {
        let open = self.directory.as_ref().unwrap().as_deref();
        let cwd = files.root.root_id(&self.cwd);
        let Some(how) = self.how else {
            let out = files.stat_name(cwd, open, &self.bytes, s.op_flags(), s.length())?;
            return Ok(self.output(files, s, Box::new(out)));
        };
        if s.opcode() == 28 && s.op_flags() != 0 {
            return Err(22);
        }
        if self.bytes.is_empty() {
            return Err(2);
        }
        if files.root.pending() && how.flags() & (O_CREAT | O_TRUNC) != 0 {
            return Ok(Step::Wait);
        }
        sysctl::admit(1)?;
        if s.file_index() == 0 {
            files.table.available(0, process::nofile()).ok_or(24u32)?;
        }
        let base = match open {
            Some(open) => files.open_base(open)?,
            None => cwd,
        };
        match files.prepare_open(base, &self.bytes, how)? {
            Prepared::Ready(slot) => {
                Ok(Step::Ready(ring.publish_open(files, s.file_index(), slot)))
            }
            Prepared::Storage(slot) => {
                let ticket = if s.file_index() == 0 {
                    // Prechecked above, with no scheduling point since.
                    Some(files.table.reserve::<1>(process::nofile()).unwrap())
                } else {
                    None
                };
                self.pending = Pending::Storage(slot, ticket);
                Ok(Step::Write)
            }
            Prepared::Fifo(slot, epoch) => Ok(self.fifo_step(files, ring, s, slot, epoch)),
        }
    }
    fn output(&mut self, files: &Files, s: &UringSqe, out: Box<[u8; 256]>) -> Step {
        if let Some(page) = vectors::pending_range(&files.root, s.offset(), out.len(), true) {
            self.pending = Pending::Stat(out);
            return Step::Page(page);
        }
        Step::Ready(memory::store(s.offset(), &out[..]).map(|_| 0))
    }
    fn fifo_step(
        &mut self,
        files: &mut Files,
        ring: &Ring,
        s: &UringSqe,
        mut slot: Slot,
        epoch: u64,
    ) -> Step {
        if !Files::fifo_ready(&slot, epoch) {
            self.pending = Pending::Fifo(slot, epoch);
            return Step::Ready(Err(11));
        }
        if slot.open.flags.get() & trames_kernel::files::status::O_DIRECT != 0 {
            return Step::Ready(Err(22));
        }
        files.hub.open(&files.root, &mut slot);
        Step::Ready(ring.publish_open(files, s.file_index(), slot))
    }
}
