// SPDX-License-Identifier: GPL-3.0-or-later
//! Accepted direct descriptor operations. All user copies and provider work
//! run outside the ring lock. Never expose an intermediate fd to a peer.
use super::*;
use trames_kernel::files::uring::direct::{self, Delivery, Files, ALLOC};
use trames_memory::MemoryError;
use trames_vfs::DescriptorFactory;

pub(super) struct Operation {
    pub(super) output: DescriptorFactory,
    done: u32,
    input: file_input::Bytes,
    ordinary: Option<file_input::Pair>,
    pending: Option<Publication>,
}
struct Publication {
    ring: Weak<Uring>,
    delivery: Delivery,
    slots: Vec<u32>,
    copy: crate::copy_replay::Replay,
}
impl Drop for Publication {
    fn drop(&mut self) {
        if self.slots.is_empty() {
            return;
        }
        let Some(ring) = self.ring.upgrade() else {
            return;
        };
        let mut retired = Vec::new();
        let mut state = ring.state.lock().unwrap();
        let State { files, queue, .. } = &mut *state;
        if let Some(files) = files {
            for i in self.slots.drain(..) {
                if let Some(old) = files.rollback(i, &self.delivery, queue) {
                    retired.push(old);
                }
            }
        }
        drop(state);
        drop(retired);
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
impl Operation {
    fn publish(
        &mut self,
        ring: &Arc<Uring>,
        address: u64,
        dest: u32,
        files: impl IntoIterator<Item = UringFile>,
    ) -> Result<()> {
        let mut pending = Publication {
            ring: Arc::downgrade(ring),
            delivery: Delivery::default(),
            slots: Vec::new(),
            copy: Default::default(),
        };
        let mut files = files.into_iter();
        transact(ring, |table| {
            for (i, file) in files.by_ref().enumerate() {
                let encoded = if dest == ALLOC {
                    ALLOC
                } else {
                    dest + i as u32
                };
                let slot = table.install(encoded, file, Some(&pending.delivery))?;
                pending.slots.push(slot);
            }
            Ok(())
        })?;
        let bytes: Vec<u8> = pending
            .slots
            .iter()
            .flat_map(|slot| slot.to_le_bytes())
            .collect();
        pending.copy.capture(address, &bytes);
        self.pending = Some(pending);
        Ok(())
    }
    fn copy(&mut self, memory: &mut impl CpuMemory) -> std::result::Result<(), MemoryError> {
        let pending = self.pending.as_mut().unwrap();
        pending.copy.progress(memory)?;
        pending.slots.clear();
        self.pending = None;
        Ok(())
    }
    fn update(
        &mut self,
        ring: &Arc<Uring>,
        factory: &DescriptorFactory,
        s: &UringSqe,
        memory: &mut impl CpuMemory,
    ) -> std::result::Result<i32, Stop> {
        let offset = s.offset() as u32;
        if self.done == 0 && self.pending.is_none() {
            direct::update_bounds(&ring.state.lock().unwrap().files, offset, s.length())?;
        }
        while self.done < s.length() {
            if self.pending.is_some() {
                self.copy(memory)?;
                self.done += 1;
                continue;
            }
            let at = s
                .address()
                .checked_add(4 * u64::from(self.done))
                .ok_or(Errno(14))?;
            let fd =
                u32::from_le_bytes(file_input::Reader::new(memory, &self.input).read_array(at)?);
            self.input.clear();
            let file = || {
                factory
                    .files()
                    .uring_file(fd)
                    .and_then(|f| ring.bind_file(&f))
            };
            if offset == ALLOC {
                self.publish(ring, at, ALLOC, [file()?])?;
                continue;
            }
            if fd != u32::MAX - 1 {
                let value = (fd != u32::MAX).then(file).transpose();
                transact(ring, |table| table.update(offset + self.done, value))?;
            }
            self.done += 1;
        }
        Ok(self.done as i32)
    }
    fn pipe(
        &mut self,
        ring: &Arc<Uring>,
        factory: &DescriptorFactory,
        s: &UringSqe,
        memory: &mut impl CpuMemory,
    ) -> std::result::Result<i32, Stop> {
        if s.file_index() == 0 {
            if self.ordinary.is_none() {
                self.ordinary = Some(file_input::Pair::new(
                    factory.prepare_pipe(crate::uring::open_flags(s.op_flags()))?,
                    s.address(),
                ));
            }
            self.ordinary
                .as_mut()
                .unwrap()
                .progress(memory)
                .map_err(|e| Stop::Wait(e.wait))??;
        } else {
            if self.pending.is_none() {
                let [r, w] = self.output.pipe(crate::uring::open_flags(s.op_flags()))?;
                let bind = |fd| ring.bind_file(&self.output.files().uring_file(fd)?);
                self.publish(ring, s.address(), s.file_index(), [bind(r)?, bind(w)?])?;
            }
            self.copy(memory)?;
        }
        Ok(0)
    }
}
enum Stop {
    Wait(Arc<trames_memory::PageWait>),
    Error(Errno),
}
impl From<Errno> for Stop {
    fn from(e: Errno) -> Self {
        Self::Error(e)
    }
}
impl From<MemoryError> for Stop {
    fn from(e: MemoryError) -> Self {
        match e {
            MemoryError::Pending(f) => Self::Wait(f.wait),
            _ => Self::Error(Errno(14)),
        }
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
            done: 0,
            input: Default::default(),
            ordinary: None,
            pending: None,
        })
    });
    if matches!(s.opcode(), 20 | 62) {
        let result = if s.opcode() == 20 {
            op.update(&original, &context.factory, s, memory)
        } else {
            op.pipe(&original, &context.factory, s, memory)
        };
        return match result {
            Ok(n) => Ok((n, true)),
            Err(Stop::Wait(page)) => {
                call.page = Some(page);
                Err(Errno(11))
            }
            Err(Stop::Error(e)) => {
                op.pending = None;
                if op.done != 0 {
                    Ok((op.done as i32, true))
                } else {
                    Err(e)
                }
            }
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
    let slot = transact(ring, |table| table.install(dest, file, None))?;
    Ok((if dest == ALLOC { slot as i32 } else { 0 }, true))
}
