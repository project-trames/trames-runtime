// SPDX-License-Identifier: GPL-3.0-or-later
//! x11rb adapter for the original byte-only Xwayland control connection.
use std::{collections::VecDeque, io};
use trames_platform::{fd::AsRawFd, unix_net::UnixStream};
use x11rb::{
    rust_connection::{PollMode, Stream},
    utils::RawFdContainer,
};
#[derive(Debug)]
pub(super) struct XwmStream(pub UnixStream);
impl Stream for XwmStream {
    fn poll(&self, mode: PollMode) -> io::Result<()> {
        let mut source = trames_platform::pollfd {
            fd: self.0.as_raw_fd(),
            events: if mode.readable() {
                trames_platform::POLLIN
            } else {
                0
            } | if mode.writable() {
                trames_platform::POLLOUT
            } else {
                0
            },
            revents: 0,
        };
        loop {
            // SAFETY: original endpoint retained through the blocking wait.
            if unsafe { trames_platform::poll(&mut source, 1, -1) } >= 0 {
                return Ok(());
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }
    fn read(&self, bytes: &mut [u8], _: &mut Vec<RawFdContainer>) -> io::Result<usize> {
        let mut rights = VecDeque::new();
        let count = self.0.receive_nonblocking(bytes, &mut rights)?;
        if !rights.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "ancillary descriptors on XWM control connection",
            ));
        }
        Ok(count)
    }
    fn write(&self, bytes: &[u8], fds: &mut Vec<RawFdContainer>) -> io::Result<usize> {
        if !fds.is_empty() {
            return Err(io::ErrorKind::Unsupported.into());
        }
        self.0.send_nonblocking(bytes, &[])
    }
}
