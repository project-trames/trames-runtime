// SPDX-License-Identifier: GPL-3.0-or-later
//! Bind common descriptor operations to the issuing task's table and pages.
use super::{registration::State, *};
use alloc::vec::Vec;
use trames_kernel::files::{
    uring::{
        direct as common,
        resources::{Failure, Import},
        UringSqe,
    },
    Errno,
};

impl Files {
    pub(super) fn ring_file(&self, fd: u32) -> Result<Rc<Description>, Errno> {
        let open = &self.slot(fd).map_err(Errno)?.open;
        if matches!(open.object, Object::Ring(_)) || open.flags.path_only() {
            return Err(Errno(9));
        }
        Ok(open.clone())
    }
}
impl Ring {
    pub(super) fn install(&self, dest: u32, slot: Slot) -> ResultCode {
        self.transact(|table| table.create(dest, slot.open))
            .map(|n| n as u64)
            .map_err(|e| e.0)
    }
    pub(super) fn publish_open(&self, files: &mut Files, dest: u32, slot: Slot) -> ResultCode {
        if dest == 0 {
            files.install_slot(slot)
        } else {
            self.install(dest, slot)
        }
    }
    fn transact<R>(
        &self,
        f: impl FnOnce(&mut common::Files<'_, Rc<Description>>) -> Result<R, Errno>,
    ) -> Result<R, Errno> {
        let mut retired = Vec::new();
        let mut state = self.state.borrow_mut();
        let State { files, queue, .. } = &mut *state;
        let result = f(&mut common::Files {
            table: files,
            queue,
            retired: &mut retired,
        });
        drop(state);
        drop(retired);
        result
    }
}
#[derive(Default)]
pub(super) struct Operation {
    fixed: common::Operation,
    ordinary: Option<pipe::Pair>,
}
impl Operation {
    pub(super) fn cancel(&mut self, ring: &Ring, files: &mut Files, task: usize) {
        if let Some(pair) = self.ordinary.take() {
            pair.cancel(files, task);
        }
        if self.fixed.pending() {
            let _ = ring.transact(|slots| {
                self.fixed.rollback(slots);
                Ok(())
            });
        }
    }
}
struct Access<'a> {
    ring: &'a Ring,
    files: &'a mut Files,
    page: Option<memory::FileFrame>,
}
impl Access<'_> {
    fn require(&mut self, at: u64, len: usize, write: bool) -> Import<()> {
        self.page = vectors::pending_range(&self.files.root, at, len, write);
        if self.page.is_some() {
            Err(Failure::Retry)
        } else {
            Ok(())
        }
    }
}
impl common::Access for Access<'_> {
    type File = Rc<Description>;
    fn transact<R>(
        &mut self,
        f: impl FnOnce(&mut common::Files<'_, Self::File>) -> Result<R, Errno>,
    ) -> Result<R, Errno> {
        self.ring.transact(f)
    }
    fn file(&mut self, fd: u32) -> Result<Self::File, Errno> {
        self.files.ring_file(fd)
    }
    fn pipe(&mut self, flags: u32) -> Result<[Self::File; 2], Errno> {
        Ok(self
            .files
            .make_pipe(flags)
            .map_err(Errno)?
            .map(|end| end.open))
    }
    fn read(&mut self, at: u64, b: &mut [u8]) -> Import<()> {
        self.require(at, b.len(), false)?;
        memory::read(at, b).map_err(|e| Errno(e).into())
    }
    fn write(&mut self, at: u64, b: &[u8]) -> Import<()> {
        self.require(at, b.len(), true)?;
        memory::store(at, b).map_err(|e| Errno(e).into())
    }
}

pub(super) fn issue(
    ring: &Ring,
    files: &mut Files,
    s: &UringSqe,
    open: Option<&Rc<Description>>,
    op: &mut Option<Box<Operation>>,
    reply: Option<ResultCode>,
) -> transfer::Step {
    use transfer::Step;
    let dest = s.file_index();
    let fd = s.fd() as u32;
    let result = match s.opcode() {
        19 if dest == 0 => {
            if files
                .slot(fd)
                .is_ok_and(|slot| matches!(slot.open.object, Object::Ring(_)))
            {
                Err(9)
            } else {
                files.close(fd)
            }
        }
        19 => ring
            .transact(|table| table.close(dest - 1))
            .map(|_| 0)
            .map_err(|e| e.0),
        54 => files.install_slot(Slot {
            open: open.unwrap().clone(),
            flag: (s.op_flags() == 0).into(),
        }),
        45 => files
            .socket_slot(fd, s.offset() as u32 | s.op_flags(), s.length())
            .and_then(|slot| ring.publish_open(files, dest, slot)),
        62 if dest == 0 => {
            let op = op.get_or_insert_with(Default::default);
            if op.ordinary.is_none() {
                match files.prepare_pipe(s.op_flags()) {
                    Ok(pair) => op.ordinary = Some(pair),
                    Err(e) => return Step::Ready(Err(e)),
                }
            }
            if let Some(Err(e)) = reply {
                op.cancel(ring, files, crate::schedule::slot());
                Err(e)
            } else if let Some(page) = vectors::pending_range(&files.root, s.address(), 8, true) {
                return Step::Page(page);
            } else {
                op.ordinary.take().unwrap().publish(files, s.address())
            }
        }
        20 | 62 => {
            let mut access = Access {
                ring,
                files,
                page: None,
            };
            let op = op.get_or_insert_with(Default::default);
            match op
                .fixed
                .drive(&mut access, s, reply.and_then(Result::err).map(Errno))
            {
                Ok(n) => Ok(n as u64),
                Err(Failure::Retry) => return Step::Page(access.page.unwrap()),
                Err(Failure::Error(e)) => Err(e.0),
            }
        }
        _ => unreachable!(),
    };
    Step::Ready(result)
}
