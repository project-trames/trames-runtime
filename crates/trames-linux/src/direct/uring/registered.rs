// SPDX-License-Identifier: GPL-3.0-or-later
//! Registered rings belong to one task, even with CLONE_FILES. A parked
//! control retains that task's table, not a lookup by a reusable TID.
use super::*;
use std::sync::Mutex;
use trames_kernel::files::uring::registered::{
    operation, registered_target, CloneBuffers, RingFiles, Update, ENTER_REGISTERED,
};
use trames_memory::{MemoryError, PageFault};
use trames_vfs::{SharedFd, SharedFiles};

type Slots = Arc<Mutex<RingFiles<SharedFd>>>;
#[derive(Default)]
pub(super) struct Tasks(Mutex<BTreeMap<u32, Slots>>);
impl Tasks {
    fn slots(&self, task: u32, create: bool) -> Option<Slots> {
        let mut tasks = self.0.lock().unwrap();
        if create {
            Some(tasks.entry(task).or_default().clone())
        } else {
            tasks.get(&task).cloned()
        }
    }
    pub(super) fn forget(&self, task: u32) {
        let old = self.0.lock().unwrap().remove(&task);
        drop(old);
    }
}
fn lookup(slots: Option<&Slots>, index: u32) -> Result<Arc<Uring>> {
    slots
        .ok_or(Errno(22))?
        .lock()
        .unwrap()
        .lookup(index)?
        .uring()
        .ok_or(Errno(95))
}
impl UringActor {
    pub(crate) fn initialized(&self, task: u32) {
        self.registered.slots(task, true);
    }
    pub(crate) fn registered_ring(&self, task: u32, index: u32) -> Result<Arc<Uring>> {
        lookup(self.registered.slots(task, false).as_ref(), index)
    }
    pub(crate) fn forget_rings(&self, task: u32) {
        self.registered.forget(task);
    }
}
impl UringSnapshot {
    pub(in crate::direct) fn setup_completed(&self, result: &Result<u64>) {
        if result.is_ok() {
            self.actor().initialized(self.task);
        }
        self.record_completed();
    }
    pub(super) fn resolve(&self, args: [u64; 6], register: bool) -> Result<Arc<Uring>> {
        let index = args[0] as u32;
        let registered = if register {
            registered_target(index, args[1])?
        } else {
            args[3] as u32 & ENTER_REGISTERED != 0
        };
        if registered {
            return self.actor().registered_ring(self.task, index);
        }
        if let Some(files) = &self.membership {
            return files.ring_binding(index)?.uring().ok_or(Errno(95));
        }
        self.ring(index).ok_or(Errno(9))
    }
}

#[derive(Default)]
pub(crate) struct Control {
    slots: Option<Slots>,
    done: u32,
    pending: Option<(u32, SharedFd)>,
    input: file_input::Bytes,
    output: crate::copy_replay::Replay,
}
enum Stop {
    Error(Errno),
    Fault(PageFault),
}
impl From<Errno> for Stop {
    fn from(e: Errno) -> Self {
        Self::Error(e)
    }
}
impl From<MemoryError> for Stop {
    fn from(e: MemoryError) -> Self {
        match e {
            MemoryError::Pending(fault) => Self::Fault(fault),
            _ => Self::Error(Errno(14)),
        }
    }
}
impl Control {
    pub(crate) fn new(actor: &UringActor, task: u32, args: [u64; 6]) -> Option<Self> {
        let op = operation(args[1]);
        if !matches!(op, 20 | 21 | 30) {
            return None;
        }
        let create = op == 20 && Update::count(args[3] as u32).is_ok();
        Some(Self {
            slots: actor.registered.slots(task, create),
            ..Default::default()
        })
    }
    pub(crate) fn progress(
        &mut self,
        ring: &Arc<Uring>,
        files: &SharedFiles,
        args: [u64; 6],
        memory: &mut impl CpuMemory,
    ) -> std::result::Result<Result<u64>, PageFault> {
        match self.run(ring, files, args, memory) {
            Ok(n) => Ok(Ok(n)),
            Err(Stop::Fault(fault)) => Err(fault),
            Err(Stop::Error(e)) if self.done == 0 => Ok(Err(e)),
            Err(Stop::Error(_)) => Ok(Ok(u64::from(self.done))),
        }
    }
    fn run(
        &mut self,
        ring: &Arc<Uring>,
        files: &SharedFiles,
        args: [u64; 6],
        memory: &mut impl CpuMemory,
    ) -> std::result::Result<u64, Stop> {
        let (op, arg, n) = (operation(args[1]), args[2], args[3] as u32);
        if op == 30 {
            if n != 1 || arg == 0 {
                return Err(Errno(22).into());
            }
            let bytes = file_input::Reader::new(memory, &self.input).read_array::<32>(arg)?;
            let spec = CloneBuffers::decode(&bytes, ring.state.lock().unwrap().buffers.is_some())?;
            let src = if spec.registered {
                lookup(self.slots.as_ref(), spec.source)?
            } else {
                files.ring_binding(spec.source)?.uring().ok_or(Errno(95))?
            };
            return Ok(ring.clone_buffers(&src, &spec)?);
        }
        let count = Update::count(n)?;
        let Some(slots) = &self.slots else {
            return Ok(0);
        };
        while self.done < count {
            if self.pending.is_none() {
                let at = arg
                    .checked_add(16 * u64::from(self.done))
                    .ok_or(Errno(14))?;
                let mut bytes =
                    file_input::Reader::new(memory, &self.input).read_array::<16>(at)?;
                let update = Update::decode(&bytes, op == 21)?;
                if op == 21 {
                    let removed = slots.lock().unwrap().remove(update.index);
                    drop(removed);
                } else {
                    let file = files.ring_binding(update.fd)?;
                    let index = slots.lock().unwrap().vacancy(update.index)?;
                    bytes[..4].copy_from_slice(&index.to_le_bytes());
                    self.output.capture(at, &bytes);
                    self.pending = Some((index, file));
                }
            }
            // Only this task can execute a control on this table. Delay publication
            // until copyout succeeds so a fault or cancellation rolls back one slot.
            if self.pending.is_some() {
                self.output.progress(memory)?;
                let (index, file) = self.pending.take().unwrap();
                slots.lock().unwrap().install(index, file);
                self.output = Default::default();
            }
            self.input.clear();
            self.done += 1;
        }
        Ok(u64::from(self.done))
    }
}
