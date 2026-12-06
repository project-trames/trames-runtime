// SPDX-License-Identifier: GPL-3.0-or-later
//! Directional nonblocking host pipes used by the existing clipboard bridge.
use super::{
    fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd},
    unix_net::UnixStream,
};
use std::{
    io::{self, Read, Write},
    net::Shutdown,
    os::windows::io::IntoRawSocket,
};
use windows_sys::Win32::Networking::WinSock::{recv, send};
pub struct NativePipe(OwnedFd);
impl NativePipe {
    pub fn is_pipe(fd: &OwnedFd) -> io::Result<bool> {
        Ok(matches!(
            fd.as_raw_fd(),
            RawFd::PipeRead(_) | RawFd::PipeWrite(_)
        ))
    }
    pub fn import(fd: OwnedFd) -> io::Result<Self> {
        if Self::is_pipe(&fd)? {
            Ok(Self(fd))
        } else {
            Err(io::ErrorKind::InvalidInput.into())
        }
    }
    pub fn pair() -> io::Result<(Self, Self)> {
        let (read, write) = UnixStream::pair()?;
        read.shutdown(Shutdown::Write)?;
        write.shutdown(Shutdown::Read)?;
        let read = read
            .into_socket()
            .into_raw_socket()
            .try_into()
            .expect("native SOCKET width");
        let write = write
            .into_socket()
            .into_raw_socket()
            .try_into()
            .expect("native SOCKET width");
        // SAFETY: two newly transferred owned sockets; kind records direction.
        Ok(unsafe {
            (
                Self(OwnedFd::from_raw_fd(RawFd::PipeRead(read))),
                Self(OwnedFd::from_raw_fd(RawFd::PipeWrite(write))),
            )
        })
    }
    pub fn writable(&self) -> io::Result<bool> {
        Ok(matches!(self.0.as_raw_fd(), RawFd::PipeWrite(_)))
    }
    pub fn into_fd(self) -> OwnedFd {
        self.0
    }
}
impl AsFd for NativePipe {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}
impl Read for NativePipe {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        let size = bytes.len().min(i32::MAX as usize) as i32;
        let count = unsafe { recv(self.0.as_raw_fd().socket()?, bytes.as_mut_ptr(), size, 0) };
        if count < 0 {
            Err(super::fd::socket_error())
        } else {
            Ok(count as usize)
        }
    }
}
impl Write for NativePipe {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let size = bytes.len().min(i32::MAX as usize) as i32;
        let count = unsafe { send(self.0.as_raw_fd().socket()?, bytes.as_ptr(), size, 0) };
        if count < 0 {
            Err(super::fd::socket_error())
        } else {
            Ok(count as usize)
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
