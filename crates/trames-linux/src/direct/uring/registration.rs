// SPDX-License-Identifier: GPL-3.0-or-later
//! Original io_uring registration across metadata, pin and output waits.
use super::*;
pub struct Registration {
    control: Option<registered::Control>,
    ring: Arc<Uring>,
    args: [u64; 6],
    files: trames_vfs::SharedFiles,
    pending: crate::uring::resources::Pending,
    result: Option<Result<u64>>,
    resources: trames_vfs::CgroupResourceContext,
}
impl Registration {
    pub(super) fn new(
        ring: Arc<Uring>,
        args: [u64; 6],
        files: trames_vfs::SharedFiles,
        resources: trames_vfs::CgroupResourceContext,
        control: Option<registered::Control>,
    ) -> Self {
        Self {
            control,
            ring,
            args,
            files,
            pending: Default::default(),
            result: None,
            resources,
        }
    }
    pub fn resume(
        mut self: Box<Self>,
        source: &DirectSyscalls,
        memory: &mut impl CpuMemory,
        pid: u32,
        target: &Weak<dyn IoWake>,
    ) -> IoAttempt {
        let _resources = self.resources.enter();
        if let Some(control) = &mut self.control {
            return match control.progress(&self.ring, &self.files, memory) {
                Ok(result) => {
                    source.urings.record_completed();
                    IoAttempt::Complete(result)
                }
                Err(fault) => {
                    let args = self.args;
                    source.park_input(
                        file_input::Accepted::Registration(self),
                        fault,
                        427,
                        args,
                        pid,
                        target,
                    )
                }
            };
        }
        if self.result.is_none() {
            let result = crate::uring::register(
                &self.ring,
                self.args,
                self.files.descriptor_limit(),
                source.resources.as_ref().map_or_else(
                    || self.ring.pin_limit(),
                    |factory| factory.memory_limits.locked(),
                ),
                Some(&mut self.pending),
                memory,
                |fd| Some(self.files.uring_file(fd)),
            );
            let fault = self.pending.fault.take();
            if let Some(fault) = fault {
                let args = self.args;
                return source.park_input(
                    file_input::Accepted::Registration(self),
                    fault,
                    427,
                    args,
                    pid,
                    target,
                );
            }
            let Some(result) = result else {
                return IoAttempt::FileCheckpoint(file::FileCheckpoint::new(
                    file::FileBoundary::Registration(self),
                ));
            };
            self.result = Some(result);
            self.ring.readiness.notify_locked();
        }
        let mut result = self.result.unwrap();
        if result.is_ok() {
            use trames_kernel::files::uring::resources::Failure;
            match self.pending.copy_out(memory) {
                Ok(()) => {}
                Err(Failure::Retry) => {
                    let fault = self.pending.fault.take().expect("pending output page");
                    let args = self.args;
                    return source.park_input(
                        file_input::Accepted::Registration(self),
                        fault,
                        427,
                        args,
                        pid,
                        target,
                    );
                }
                Err(Failure::Error(e)) => result = Err(e),
            }
        }
        source.urings.record_completed();
        IoAttempt::Complete(result)
    }
}
