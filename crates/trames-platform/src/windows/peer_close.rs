// SPDX-License-Identifier: GPL-3.0-or-later
//! Original protocol endpoint retirement, independent of unread bytes or
//! duplicate socket handles retained by readiness registrations.
use super::{fd::RawFd, unix_net::UnixStream};
use std::io;
use windows_sys::Win32::{
    Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT},
    System::Threading::WaitForSingleObject,
};
pub struct PeerClose {
    socket: UnixStream,
}
impl From<UnixStream> for PeerClose {
    fn from(socket: UnixStream) -> Self {
        Self { socket }
    }
}
impl PeerClose {
    pub fn wait_fd(&self) -> io::Result<(RawFd, i16)> {
        Ok((self.socket.close_event(), super::POLLIN))
    }
    pub fn closed(&self) -> io::Result<bool> {
        // SAFETY: the original endpoint retains the manual-reset event. A
        // deciding check never clears the event needed by an idle executor.
        match unsafe { WaitForSingleObject(self.socket.close_event().handle()? as _, 0) } {
            WAIT_OBJECT_0 => Ok(true),
            WAIT_TIMEOUT => Ok(false),
            _ => Err(io::Error::last_os_error()),
        }
    }
}
