// SPDX-License-Identifier: GPL-3.0-or-later
//! Windows same-process Wayland transport with retained native capabilities.
use crate::io;
use crate::prelude::*;
use alloc::collections::VecDeque;
use trames_platform::{
    fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd},
    unix_net::UnixStream,
};
pub const MAX_FDS_OUT: usize = 28;
pub const MAX_BYTES_OUT: usize = 4096;
#[derive(Debug)]
pub struct NativeSocket {
    stream: UnixStream,
}
impl From<UnixStream> for NativeSocket {
    fn from(stream: UnixStream) -> Self {
        Self { stream }
    }
}
impl NativeSocket {
    pub fn send_msg(&self, bytes: &[u8], fds: &[OwnedFd]) -> io::Result<usize> {
        let borrowed: Vec<_> = fds.iter().map(AsFd::as_fd).collect();
        self.stream.send_nonblocking(bytes, &borrowed)
    }
    pub fn rcv_msg(&self, bytes: &mut [u8], fds: &mut VecDeque<OwnedFd>) -> io::Result<usize> {
        self.stream.receive_nonblocking(bytes, fds)
    }
}
impl AsFd for NativeSocket {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.stream.as_fd()
    }
}
impl AsRawFd for NativeSocket {
    fn as_raw_fd(&self) -> RawFd {
        self.stream.as_raw_fd()
    }
}
