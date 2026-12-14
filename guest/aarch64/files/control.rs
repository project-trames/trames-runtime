// SPDX-License-Identifier: GPL-3.0-or-later
//! File status belongs to the open description. CLOEXEC is per descriptor.
use super::{memory, ResultCode, Slot};
use trames_kernel::files::{
    status::control::{Change, Control, Resource, Transfer},
    Errno,
};
impl Resource for Slot {
    fn change(&self, change: Change) -> Result<(), Errno> {
        match change {
            Change::Nonblocking(on) => {
                self.open.flags.swap_nonblocking(on).ok_or(Errno(9))?;
            }
            Change::Cloexec(on) => self.flag.set(on),
            _ => return Err(Errno(25)),
        }
        Ok(())
    }
    fn owner(&self) -> Result<(u32, u32), Errno> {
        Err(Errno(25))
    }
    fn signal(&self) -> u32 {
        0
    }
}
impl Slot {
    pub(super) fn status_ioctl(&self, request: u32, arg: u64) -> ResultCode {
        if self.open.flags.path_only() {
            return Err(9);
        }
        Control::ioctl(request, arg, false)
            .map_err(|e| e.0)?
            .progress(self, |at, transfer| match transfer {
                Transfer::Input(bytes) => memory::read(at, bytes),
                Transfer::Output(bytes) => memory::store(at, bytes),
                Transfer::Scalar(bytes) => memory::store(at, &bytes),
            })?
            .map_err(|e| e.0)
    }
}
