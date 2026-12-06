// SPDX-License-Identifier: GPL-3.0-or-later
//! One native Winsock event observer per original endpoint. Descriptor clones
//! share that observer, avoiding competing WSAEventSelect registrations.
use super::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::io;
use windows_sys::Win32::Networking::WinSock::{
    WSACreateEvent, WSAEnumNetworkEvents, WSAEventSelect, FD_ACCEPT, FD_CLOSE, FD_CONNECT, FD_OOB,
    FD_READ, FD_WRITE, WSANETWORKEVENTS, WSA_INVALID_EVENT,
};
pub struct SocketEvents {
    // Drop removes selection before either original native owner is released.
    socket: OwnedFd,
    event: OwnedFd,
    epochs: [u64; 2],
}
impl SocketEvents {
    /// The endpoint must use this one observer for every clone. Winsock event
    /// selection belongs to the original socket, independently of handle values.
    pub fn new(socket: impl AsFd) -> io::Result<Self> {
        let socket = socket.as_fd().try_clone_to_owned()?;
        let native = socket.as_raw_fd().socket()?;
        let raw = unsafe { WSACreateEvent() };
        if raw == WSA_INVALID_EVENT {
            return Err(super::fd::socket_error());
        }
        let event = unsafe { OwnedFd::from_raw_fd(RawFd::Event(raw)) };
        if unsafe {
            WSAEventSelect(
                native,
                raw,
                (FD_READ | FD_WRITE | FD_OOB | FD_ACCEPT | FD_CONNECT | FD_CLOSE) as i32,
            )
        } != 0
        {
            return Err(super::fd::socket_error());
        }
        Ok(Self {
            socket,
            event,
            epochs: [0; 2],
        })
    }
    /// Retain the original endpoint/observer alongside a duplicate used in an
    /// outer wait. The event alone does not own the observation subscription.
    pub fn duplicate(&self) -> io::Result<OwnedFd> {
        self.event.try_clone()
    }
    pub fn sample(&mut self) -> io::Result<[u64; 2]> {
        let mut events = WSANETWORKEVENTS::default();
        // This is the sole deciding consumer, serialized by the original
        // endpoint's existing observer lock. It records edges and resets once.
        if unsafe {
            WSAEnumNetworkEvents(
                self.socket.as_raw_fd().socket()?,
                self.event.as_raw_fd().handle()?,
                &mut events,
            )
        } != 0
        {
            return Err(super::fd::socket_error());
        }
        let flags = events.lNetworkEvents as u32;
        let error = events.iErrorCode.iter().any(|code| *code != 0);
        if error || flags & (FD_READ | FD_OOB | FD_ACCEPT | FD_CLOSE) != 0 {
            self.epochs[0] = self.epochs[0].wrapping_add(1);
        }
        if error || flags & (FD_WRITE | FD_CONNECT | FD_CLOSE) != 0 {
            self.epochs[1] = self.epochs[1].wrapping_add(1);
        }
        Ok(self.epochs)
    }
}
impl Drop for SocketEvents {
    fn drop(&mut self) {
        // SAFETY: both original owners remain live through removal. Actual
        // transports were already configured nonblocking before observation.
        unsafe {
            WSAEventSelect(self.socket.as_raw_fd().socket().unwrap(), 0, 0);
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::Write,
        net::{Ipv4Addr, Shutdown},
    };
    #[test]
    fn one_original_observer_tracks_read_write_and_close_after_handle_duplication() {
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let mut writer = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (reader, _) = listener.accept().unwrap();
        reader.set_nonblocking(true).unwrap();
        let mut events = SocketEvents::new(&reader).unwrap();
        let wake = events.duplicate().unwrap();
        drop(reader);
        let mut poll = crate::pollfd {
            fd: wake.as_raw_fd(),
            events: crate::POLLIN,
            revents: 0,
        };
        assert_eq!(unsafe { crate::poll(&mut poll, 1, 2000) }, 1);
        let initial = events.sample().unwrap();
        assert!(initial[1] > 0);
        writer.write_all(b"original").unwrap();
        assert_eq!(unsafe { crate::poll(&mut poll, 1, 2000) }, 1);
        let ready = events.sample().unwrap();
        assert!(ready[0] > initial[0]);
        let mut bytes = [0; 8];
        assert_eq!(
            unsafe {
                windows_sys::Win32::Networking::WinSock::recv(
                    events.socket.as_raw_fd().socket().unwrap(),
                    bytes.as_mut_ptr(),
                    8,
                    0,
                )
            },
            8
        );
        assert_eq!(&bytes, b"original");
        writer.shutdown(Shutdown::Write).unwrap();
        assert_eq!(unsafe { crate::poll(&mut poll, 1, 2000) }, 1);
        let closed = events.sample().unwrap();
        assert!(closed[0] > ready[0] && closed[1] > ready[1]);
        assert_eq!(
            unsafe {
                windows_sys::Win32::Networking::WinSock::recv(
                    events.socket.as_raw_fd().socket().unwrap(),
                    bytes.as_mut_ptr(),
                    8,
                    0,
                )
            },
            0
        );
    }
}
