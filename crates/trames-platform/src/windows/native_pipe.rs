// SPDX-License-Identifier: GPL-3.0-or-later
//! Directional native event-backed pipes for the existing clipboard bridge.
use super::{
    fd::{AsFd, AsRawFd, BorrowedFd, ChannelAccess, OwnedFd, RawFd},
    unix_net::UnixStream,
};
use std::{
    io::{self, Read, Write},
    net::Shutdown,
};
pub struct NativePipe {
    stream: UnixStream,
    fd: OwnedFd,
}
impl NativePipe {
    pub fn is_pipe(fd: &OwnedFd) -> io::Result<bool> {
        Ok(matches!(
            fd.as_raw_fd(),
            RawFd::Channel {
                access: ChannelAccess::Read | ChannelAccess::Write,
                ..
            }
        ))
    }
    pub fn import(fd: OwnedFd) -> io::Result<Self> {
        if !Self::is_pipe(&fd)? {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let stream = UnixStream::import(&fd)?;
        Ok(Self { stream, fd })
    }
    pub fn pair() -> io::Result<(Self, Self)> {
        let (read, write) = UnixStream::pair()?;
        read.set_nonblocking(true)?;
        write.set_nonblocking(true)?;
        read.shutdown(Shutdown::Write)?;
        write.shutdown(Shutdown::Read)?;
        let mut read_fd = read.as_fd().try_clone_to_owned()?;
        read_fd.channel_access(ChannelAccess::Read)?;
        let mut write_fd = write.as_fd().try_clone_to_owned()?;
        write_fd.channel_access(ChannelAccess::Write)?;
        Ok((
            Self {
                stream: read,
                fd: read_fd,
            },
            Self {
                stream: write,
                fd: write_fd,
            },
        ))
    }
    pub fn writable(&self) -> io::Result<bool> {
        Ok(matches!(
            self.fd.as_raw_fd(),
            RawFd::Channel {
                access: ChannelAccess::Write,
                ..
            }
        ))
    }
    pub fn into_fd(self) -> OwnedFd {
        self.fd
    }
}
impl AsFd for NativePipe {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}
impl Read for NativePipe {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        self.stream.read(bytes)
    }
}
impl Write for NativePipe {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.stream.write(bytes)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
