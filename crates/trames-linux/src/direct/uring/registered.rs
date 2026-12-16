// SPDX-License-Identifier: GPL-3.0-or-later
//! Registered rings belong to one task, even with CLONE_FILES. A parked
//! control retains that task's table, not a lookup by a reusable TID.
use super::*;
use trames_kernel::files::uring::registered::{indexed, CloneBuffers, RingFiles, TaskFiles};
use trames_kernel::files::uring::{
    control,
    resources::{Failure, Import},
};
use trames_memory::PageFault;
use trames_shared::sync::Mutex;
use trames_vfs::{SharedFd, SharedFiles};

type Slots = Arc<Mutex<RingFiles<SharedFd>>>;
#[derive(Default)]
pub(super) struct Tasks(Mutex<TaskFiles<u32, Slots>>);
impl Tasks {
    fn slots(&self, task: u32, create: bool) -> Option<Slots> {
        self.0.lock().unwrap().slots(task, create)
    }
    pub(super) fn forget(&self, task: u32) {
        let old = self.0.lock().unwrap().forget(task);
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
        if indexed(args, register)? {
            return self.actor().registered_ring(self.task, index);
        }
        if let Some(files) = &self.membership {
            return files.ring_binding(index)?.uring().ok_or(Errno(95));
        }
        self.ring(index).ok_or(Errno(9))
    }
}

pub(crate) struct Control {
    slots: Option<Slots>,
    request: control::Control<SharedFd>,
}
impl Control {
    pub(crate) fn new(actor: &UringActor, task: u32, args: [u64; 6]) -> Option<Self> {
        let request = control::Control::new(args)?;
        Some(Self {
            slots: actor.registered.slots(task, request.creates_table()),
            request,
        })
    }
    pub(crate) fn progress(
        &mut self,
        ring: &Arc<Uring>,
        files: &SharedFiles,
        memory: &mut impl CpuMemory,
    ) -> core::result::Result<Result<u64>, PageFault> {
        let mut access = Access {
            ring,
            files,
            memory,
            slots: self.slots.as_ref(),
            fault: None,
        };
        match self.request.progress(&mut access) {
            Ok(n) => Ok(Ok(n)),
            Err(Failure::Error(e)) => Ok(Err(e)),
            Err(Failure::Retry) => Err(access.fault.expect("ring control waits on user memory")),
        }
    }
}
struct Access<'a, M> {
    ring: &'a Arc<Uring>,
    files: &'a SharedFiles,
    memory: &'a mut M,
    slots: Option<&'a Slots>,
    fault: Option<PageFault>,
}
impl<M: CpuMemory> control::Access for Access<'_, M> {
    type File = SharedFd;
    fn read(&mut self, at: u64, b: &mut [u8]) -> Import<()> {
        self.memory
            .read(at, b)
            .map_err(|e| crate::uring::resources::copy_error(&mut self.fault, e))
    }
    fn write(&mut self, at: u64, b: &[u8]) -> Import<()> {
        self.memory
            .write(at, b)
            .map_err(|e| crate::uring::resources::copy_error(&mut self.fault, e))
    }
    fn slots<R>(&self, f: impl FnOnce(&mut RingFiles<SharedFd>) -> R) -> Option<R> {
        Some(f(&mut self.slots?.lock().unwrap()))
    }
    fn binding(&self, fd: u32) -> Result<SharedFd> {
        self.files.ring_binding(fd)
    }
    fn occupied(&self) -> bool {
        self.ring.state.lock().unwrap().buffers.is_some()
    }
    fn clone_buffers(&self, file: &SharedFd, spec: &CloneBuffers) -> Result<u64> {
        self.ring
            .clone_buffers(&file.uring().ok_or(Errno(95))?, spec)
    }
}
