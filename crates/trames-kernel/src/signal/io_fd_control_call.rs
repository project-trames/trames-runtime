// SPDX-License-Identifier: GPL-3.0-or-later
//! One accepted OFD control, with input fragments and one output snapshot.
use super::*;
use crate::files::status::control::{self, Control, Transfer};
use crate::user_access::{Cursor, Failure, UserMemory, View};
use trames_memory::PageFault;
#[cfg(test)]
#[path = "io_fd_control_copy_tests.rs"]
mod tests;

pub struct FdControlCall {
    control: Option<Result<trames_vfs::StatusControl, Errno>>,
    routes: Option<IoRoutes>,
    domain: Option<trames_vfs::landlock::Domain>,
    number: u32,
    args: [u64; 6],
    cursor: Cursor,
    request: Option<Control>,
    fault: Option<PageFault>,
    result: Option<Result<u64, Errno>>,
}
impl FdControlCall {
    pub fn entry(number: u32, args: [u64; 6]) -> bool {
        number == 25 && control::owner_command(args[1] as u32)
            || number == 29 && control::status_ioctl(args[1] as u32)
    }
    pub fn new(
        source: &IoTask,
        routes: IoRoutes,
        files: &trames_vfs::FdFlags,
        number: u32,
        args: [u64; 6],
    ) -> Self {
        Self {
            control: Some(files.status_control(args[0] as u32)),
            routes: Some(routes),
            domain: Some(source.credentials().read().landlock.clone()),
            number,
            args,
            cursor: Cursor::default(),
            request: None,
            fault: None,
            result: None,
        }
    }
    pub fn fault(&self) -> Option<PageFault> {
        self.fault.clone()
    }
    pub fn ready(&self) -> bool {
        self.fault.as_ref().is_none_or(|fault| fault.wait.ready())
    }
    pub fn cancel(&mut self) {
        let _ = self.complete(Err(Errno(4)));
    }
    fn complete(&mut self, result: Result<u64, Errno>) -> Option<Result<u64, Errno>> {
        self.control = None;
        self.routes = None;
        self.domain = None;
        self.request = None;
        self.fault = None;
        self.result = Some(result);
        Some(result)
    }
    pub fn check(&mut self, memory: &mut impl CpuMemory) -> Option<Result<u64, Errno>> {
        if let Some(result) = self.result {
            return Some(result);
        }
        self.fault = None;
        match self.progress(memory) {
            Ok(result) => self.complete(result),
            Err(Failure::Error(errno)) => self.complete(Err(Errno(errno))),
            Err(Failure::Page(page)) => {
                self.fault = Some(page);
                None
            }
        }
    }
    fn progress(
        &mut self,
        memory: &mut impl CpuMemory,
    ) -> Result<Result<u64, Errno>, Failure<PageFault>> {
        let control = self
            .control
            .as_ref()
            .unwrap()
            .as_ref()
            .map_err(|e| Failure::Error(e.0))?;
        if self.request.is_none() {
            self.request = Some(
                control
                    .prepare_status(self.number, self.args[1] as u32, self.args[2])
                    .map_err(|e| Failure::Error(e.0))?,
            );
        }
        let owners = self
            .routes
            .as_ref()
            .unwrap()
            .async_owners(self.domain.as_ref().unwrap());
        let target = control.status_resource(self.args[0] as u32, &owners);
        let mut view = View(memory);
        self.request
            .as_mut()
            .unwrap()
            .progress(&target, |at, transfer| match transfer {
                Transfer::Input(bytes) => self.cursor.load(&mut view, at, bytes),
                Transfer::Output(bytes) => self.cursor.store(&mut view, at, bytes),
                Transfer::Scalar(bytes) => view.store(at, &bytes),
            })
    }
}
