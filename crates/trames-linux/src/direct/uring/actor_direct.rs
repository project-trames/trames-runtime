// SPDX-License-Identifier: GPL-3.0-or-later
//! Accepted direct descriptor operations. All user copies and provider work
//! run outside the ring lock. Never expose an intermediate fd to a peer.
use super::*;
use trames_kernel::files::uring::{
    direct::{self, Files},
    resources::{Failure, Import},
};
use trames_memory::MemoryError;
use trames_vfs::DescriptorFactory;

pub(super) struct Operation {
    pub(super) output: DescriptorFactory,
    ring: Weak<Uring>,
    ordinary: Option<crate::descriptor_create::Pair>,
    progress: direct::Operation,
}
impl Drop for Operation {
    fn drop(&mut self) {
        if self.progress.pending() {
            if let Some(ring) = self.ring.upgrade() {
                let _ = transact(&ring, |files| {
                    self.progress.rollback(files);
                    Ok(())
                });
            }
        }
    }
}
impl Accepted {
    pub(super) fn output<'a>(&'a self, context: &'a Execution) -> &'a DescriptorFactory {
        self.direct
            .as_ref()
            .map_or(&context.factory, |op| &op.output)
    }
}
fn transact<T>(
    ring: &Uring,
    operation: impl FnOnce(&mut Files<'_, UringFile>) -> Result<T>,
) -> Result<T> {
    let mut retired = Vec::new();
    let mut state = ring.state.lock().unwrap();
    let State { files, queue, .. } = &mut *state;
    let result = operation(&mut Files {
        table: files,
        queue,
        retired: &mut retired,
    });
    drop(state);
    drop(retired);
    result
}
struct Access<'a, M> {
    ring: &'a Arc<Uring>,
    factory: &'a DescriptorFactory,
    output: &'a DescriptorFactory,
    memory: &'a mut M,
    page: &'a mut Option<Arc<trames_memory::PageWait>>,
}
impl<M> Access<'_, M> {
    fn fault(&mut self, e: MemoryError) -> Failure {
        if let MemoryError::Pending(f) = e {
            *self.page = Some(f.wait);
            Failure::Retry
        } else {
            Errno(14).into()
        }
    }
}
impl<M: CpuMemory> direct::Access for Access<'_, M> {
    type File = UringFile;
    fn transact<R>(&mut self, f: impl FnOnce(&mut Files<'_, UringFile>) -> Result<R>) -> Result<R> {
        transact(self.ring, f)
    }
    fn file(&mut self, fd: u32) -> Result<UringFile> {
        self.ring.bind_file(&self.factory.files().uring_file(fd)?)
    }
    fn pipe(&mut self, flags: u32) -> Result<[UringFile; 2]> {
        let [r, w] = self.output.pipe(crate::uring::open_flags(flags))?;
        let bind = |fd| self.ring.bind_file(&self.output.files().uring_file(fd)?);
        Ok([bind(r)?, bind(w)?])
    }
    fn read(&mut self, at: u64, b: &mut [u8]) -> Import<()> {
        self.memory.read(at, b).map_err(|e| self.fault(e))
    }
    fn write(&mut self, at: u64, b: &[u8]) -> Import<()> {
        self.memory.write(at, b).map_err(|e| self.fault(e))
    }
}
pub(super) fn execute(
    context: &Execution,
    call: &mut Accepted,
    request: &mut Request,
    memory: &mut impl CpuMemory,
    actor: &UringActor,
    ring: &Uring,
) -> Result<(i32, bool)> {
    let s = &request.sqe;
    let dest = s.file_index();
    if s.opcode() == 54 {
        let file = request.file.as_ref().ok_or(Errno(9))?;
        let fd = context
            .factory
            .files()
            .install_uring_file(file, s.op_flags() == 0)?;
        return Ok((fd as i32, true));
    }
    if s.opcode() == 19 {
        transact(ring, |table| table.close(dest - 1))?;
        return Ok((0, true));
    }
    let original = actor
        .rings
        .lock()
        .unwrap()
        .get(&(ring as *const Uring as usize))
        .and_then(Weak::upgrade)
        .ok_or(Errno(9))?;
    let op = call.direct.get_or_insert_with(|| {
        Box::new(Operation {
            output: context.factory.uring_output(),
            ring: Arc::downgrade(&original),
            ordinary: None,
            progress: Default::default(),
        })
    });
    if s.opcode() == 62 && dest == 0 {
        if op.ordinary.is_none() {
            op.ordinary = Some(crate::descriptor_create::Pair::from_prepared(
                context
                    .factory
                    .prepare_pipe(crate::uring::open_flags(s.op_flags()))?,
                s.address(),
            ));
        }
        op.ordinary
            .as_mut()
            .unwrap()
            .progress(memory)
            .map_err(|e| {
                call.page = Some(e.wait);
                Errno(11)
            })??;
        return Ok((0, true));
    }
    if matches!(s.opcode(), 20 | 62) {
        let mut access = Access {
            ring: &original,
            factory: &context.factory,
            output: &op.output,
            memory,
            page: &mut call.page,
        };
        return match op.progress.drive(&mut access, s, None) {
            Ok(n) => Ok((n, true)),
            Err(Failure::Retry) => Err(Errno(11)),
            Err(Failure::Error(e)) => Err(e),
        };
    }
    let accepted = if s.opcode() == 13 && call.retained {
        context
            .paths
            .lock()
            .unwrap()
            .uring_original(None, |vfs| {
                crate::uring::execute::resource_network(
                    vfs,
                    Some(op.output.files()),
                    request,
                    memory,
                )
            })
            .0
            .unwrap_or(Err(Errno(95)))
    } else {
        context
            .run_shared(call, request, memory, actor, ring)
            .unwrap_or(Err(Errno(95)))
    };
    let (fd, _) = accepted?;
    let output = call.direct.take().unwrap();
    let file = original.bind_file(&output.output.files().uring_file(fd as u32)?)?;
    transact(ring, |table| table.create(dest, file)).map(|n| (n, true))
}
