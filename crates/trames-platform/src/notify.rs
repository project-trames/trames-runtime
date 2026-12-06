// SPDX-License-Identifier: GPL-3.0-or-later
//! Coalesced native readiness notifications. The original resource owns its
//! deciding state transaction; these objects carry no guest state or payload.
use crate::fd::{AsFd, BorrowedFd};
use std::io;
#[cfg(unix)]
type Native = std::os::unix::net::UnixDatagram;
#[cfg(windows)]
type Native = std::sync::Arc<crate::fd::OwnedFd>;
pub struct NotifyReceiver(Native);
pub struct NotifySender(Native);
/// One-way notification pair; a full Unix queue already represents a wake.
pub fn notification() -> io::Result<(NotifyReceiver, NotifySender)> {
    #[cfg(unix)]
    {
        let (read, write) = Native::pair()?;
        read.set_nonblocking(true)?;
        write.set_nonblocking(true)?;
        Ok((NotifyReceiver(read), NotifySender(write)))
    }
    #[cfg(windows)]
    {
        use crate::fd::{FromRawFd, OwnedFd, RawFd};
        let event = unsafe {
            windows_sys::Win32::System::Threading::CreateEventW(
                std::ptr::null(),
                1,
                0,
                std::ptr::null(),
            )
        };
        if event.is_null() {
            return Err(io::Error::last_os_error());
        }
        let event =
            std::sync::Arc::new(unsafe { OwnedFd::from_raw_fd(RawFd::Event(event as isize)) });
        Ok((NotifyReceiver(event.clone()), NotifySender(event)))
    }
}
impl NotifyReceiver {
    /// Clear while holding the original resource's deciding state transaction;
    /// a later producer update then publishes a fresh native notification.
    pub fn clear(&self) -> io::Result<()> {
        #[cfg(unix)]
        loop {
            match self.0.recv(&mut [0; 64]) {
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(error) => return Err(error),
            }
        }
        #[cfg(windows)]
        {
            use crate::fd::AsRawFd;
            if unsafe {
                windows_sys::Win32::System::Threading::ResetEvent(self.0.as_raw_fd().handle()? as _)
            } == 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }
    }
}
impl NotifySender {
    pub fn notify(&self) -> io::Result<()> {
        #[cfg(unix)]
        loop {
            match self.0.send(&[1]) {
                Ok(_) => return Ok(()),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(error) => return Err(error),
            }
        }
        #[cfg(windows)]
        {
            use crate::fd::AsRawFd;
            if unsafe {
                windows_sys::Win32::System::Threading::SetEvent(self.0.as_raw_fd().handle()? as _)
            } == 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }
    }
}
impl AsFd for NotifyReceiver {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::fd::AsRawFd;
    fn ready(receiver: &NotifyReceiver) -> bool {
        let mut fd = crate::pollfd {
            fd: receiver.as_fd().as_raw_fd(),
            events: crate::POLLIN,
            revents: 0,
        };
        // SAFETY: one live borrowed notification, no blocking or escaping borrow.
        unsafe { crate::poll(&mut fd, 1, 0) > 0 }
    }
    #[test]
    fn coalesced_notification_clears_and_can_wake_the_same_original_receiver_again() {
        let (receiver, sender) = notification().unwrap();
        assert!(!ready(&receiver));
        sender.notify().unwrap();
        sender.notify().unwrap();
        assert!(ready(&receiver));
        receiver.clear().unwrap();
        assert!(!ready(&receiver));
        sender.notify().unwrap();
        assert!(ready(&receiver));
        receiver.clear().unwrap();
        assert!(!ready(&receiver));
    }
}
