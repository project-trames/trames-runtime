// SPDX-License-Identifier: GPL-3.0-or-later
//! The original waiting executor drives Windows IOCP/AFD and waitable handles.
//! Descriptor owners outlive registrations; this adds no resource service thread.
use super::fd::RawFd;
use polling::os::iocp::PollerIocpExt;
use polling::{Event, Events, PollMode};
use std::{
    io,
    os::windows::io::{BorrowedHandle, BorrowedSocket},
    time::Instant,
};
pub const POLLIN: i16 = 1;
pub const POLLPRI: i16 = 2;
pub const POLLOUT: i16 = 4;
pub const POLLERR: i16 = 8;
pub const POLLHUP: i16 = 16;
pub const POLLNVAL: i16 = 32;
#[allow(non_camel_case_types)]
pub type nfds_t = usize;
#[derive(Clone, Copy, Debug)]
#[allow(non_camel_case_types)]
pub struct pollfd {
    pub fd: RawFd,
    pub events: i16,
    pub revents: i16,
}
#[derive(Debug)]
pub struct Poller(polling::Poller);
impl Poller {
    pub fn empty() -> io::Result<Self> {
        Ok(Self(polling::Poller::new()?))
    }
    /// # Safety
    /// The wake source must remain open until this poller drops.
    pub unsafe fn new(wake: RawFd) -> io::Result<Self> {
        let poller = Self::empty()?;
        unsafe {
            poller.register(wake, Event::readable(0), PollMode::Level, false)?;
        }
        Ok(poller)
    }
    // IOCP handles cannot be nested in a waitable-handle registration. Native
    // embeddings register their actual resource sources in this same queue.
    /// # Safety
    /// The exact original resource remains open through remove/poller Drop.
    pub unsafe fn set(&self, fd: RawFd, write: bool, id: u64, rearm: bool) -> io::Result<()> {
        let key = usize::try_from(id).map_err(|_| io::ErrorKind::InvalidInput)?;
        unsafe { self.register(fd, Event::new(key, !write, write), PollMode::Oneshot, rearm) }
    }
    unsafe fn register(
        &self,
        fd: RawFd,
        event: Event,
        mode: PollMode,
        rearm: bool,
    ) -> io::Result<()> {
        match fd {
            RawFd::Socket(_) => {
                let socket = unsafe {
                    BorrowedSocket::borrow_raw(
                        fd.socket()?.try_into().expect("native SOCKET width"),
                    )
                };
                if rearm {
                    self.0.modify_with_mode(socket, event, mode)
                } else {
                    unsafe { self.0.add_with_mode(&socket, event, mode) }
                }
            }
            _ => {
                let handle =
                    unsafe { BorrowedHandle::borrow_raw(fd.wait_handle(event.writable)? as _) };
                if rearm {
                    self.0.modify_waitable(handle, event, mode)
                } else {
                    unsafe { self.0.add_waitable(&handle, event, mode) }
                }
            }
        }
    }
    pub fn remove(&self, fd: RawFd, write: bool) {
        match fd {
            RawFd::Socket(_) => {
                if let Ok(raw) = fd.socket() {
                    let socket = unsafe {
                        BorrowedSocket::borrow_raw(raw.try_into().expect("native SOCKET width"))
                    };
                    let _ = self.0.delete(socket);
                }
            }
            _ => {
                if let Ok(raw) = fd.wait_handle(write) {
                    let handle = unsafe { BorrowedHandle::borrow_raw(raw as _) };
                    let _ = self.0.remove_waitable(handle);
                }
            }
        }
    }
    pub fn wait(&self, deadline: Option<Instant>) -> io::Result<Vec<u64>> {
        Ok(self
            .wait_events(deadline)?
            .into_iter()
            .map(|event| event.key as u64)
            .collect())
    }
    fn wait_events(&self, deadline: Option<Instant>) -> io::Result<Vec<Event>> {
        let mut events = Events::new();
        loop {
            match self.0.wait(
                &mut events,
                deadline.map(|at| at.saturating_duration_since(Instant::now())),
            ) {
                Ok(_) => return Ok(events.iter().collect()),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
    }
}
fn ready_now(entries: &mut [pollfd]) -> io::Result<usize> {
    use windows_sys::Win32::{
        Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT},
        Networking::WinSock::{
            WSAPoll, POLLERR as WSA_ERR, POLLHUP as WSA_HUP, POLLNVAL as WSA_NVAL,
            POLLRDBAND as WSA_PRI, POLLRDNORM, POLLWRNORM, WSAPOLLFD,
        },
        System::Threading::WaitForSingleObject,
    };
    let mut sockets = Vec::new();
    let mut indices = Vec::new();
    for (index, entry) in entries.iter_mut().enumerate() {
        entry.revents = 0;
        if entry.fd == -1 {
            continue;
        }
        if let RawFd::Socket(socket) = entry.fd {
            sockets.push(WSAPOLLFD {
                fd: socket,
                events: if entry.events & POLLIN != 0 {
                    POLLRDNORM
                } else {
                    0
                } | if entry.events & POLLOUT != 0 {
                    POLLWRNORM
                } else {
                    0
                } | if entry.events & POLLPRI != 0 {
                    WSA_PRI
                } else {
                    0
                },
                revents: 0,
            });
            indices.push(index);
        } else if matches!(entry.fd, RawFd::File(_) | RawFd::Crt(_)) {
            entry.revents = entry.events & (POLLIN | POLLOUT);
        } else {
            for write in [false, true] {
                let requested = entry.events & if write { POLLOUT } else { POLLIN | POLLPRI };
                if requested == 0 {
                    continue;
                }
                // SAFETY: caller retains each original source through this query.
                match unsafe { WaitForSingleObject(entry.fd.wait_handle(write)? as _, 0) } {
                    WAIT_OBJECT_0 => entry.revents |= requested,
                    WAIT_TIMEOUT => {}
                    _ => return Err(io::Error::last_os_error()),
                }
            }
        }
    }
    if !sockets.is_empty() {
        if unsafe {
            WSAPoll(
                sockets.as_mut_ptr(),
                sockets
                    .len()
                    .try_into()
                    .map_err(|_| io::ErrorKind::InvalidInput)?,
                0,
            )
        } < 0
        {
            return Err(super::fd::socket_error());
        }
        for (source, index) in sockets.into_iter().zip(indices) {
            let entry = &mut entries[index];
            if source.revents & POLLRDNORM != 0 {
                entry.revents |= entry.events & POLLIN;
            }
            if source.revents & POLLWRNORM != 0 {
                entry.revents |= entry.events & POLLOUT;
            }
            if source.revents & WSA_PRI != 0 {
                entry.revents |= entry.events & POLLPRI;
            }
            if source.revents & WSA_ERR != 0 {
                entry.revents |= POLLERR;
            }
            if source.revents & WSA_HUP != 0 {
                entry.revents |= POLLHUP;
            }
            if source.revents & WSA_NVAL != 0 {
                entry.revents |= POLLNVAL;
            }
        }
    }
    Ok(entries.iter().filter(|entry| entry.revents != 0).count())
}
/// # Safety
/// The entries are a valid exclusive array for the duration; every source is
/// retained by its original caller. All transient registrations are removed
/// before returning, including on any setup/wait error.
pub unsafe fn poll(fds: *mut pollfd, count: nfds_t, timeout: i32) -> i32 {
    let operation = || -> io::Result<i32> {
        let entries = unsafe { std::slice::from_raw_parts_mut(fds, count) };
        let ready = ready_now(entries)?;
        if ready != 0 || timeout == 0 {
            return Ok(ready as i32);
        }
        let poller = Poller::empty()?;
        struct Registrations<'a> {
            poller: &'a Poller,
            entries: Vec<(RawFd, bool)>,
        }
        impl Drop for Registrations<'_> {
            fn drop(&mut self) {
                for (fd, write) in &self.entries {
                    self.poller.remove(*fd, *write);
                }
            }
        }
        let mut retained = Registrations {
            poller: &poller,
            entries: Vec::new(),
        };
        for (index, entry) in entries.iter().enumerate() {
            if entry.fd == -1 {
                continue;
            }
            let read = entry.events & (POLLIN | POLLPRI) != 0;
            let write = entry.events & POLLOUT != 0;
            let events: Vec<_> = if matches!(entry.fd, RawFd::Channel { .. }) {
                [
                    (read, Event::readable(index)),
                    (write, Event::writable(index)),
                ]
                .into_iter()
                .filter_map(|(enabled, event)| enabled.then_some(event))
                .collect()
            } else if matches!(entry.fd, RawFd::Socket(_)) {
                let mut event =
                    Event::new(index, entry.events & POLLIN != 0, write).with_interrupt();
                event.set_priority(entry.events & POLLPRI != 0);
                vec![event]
            } else {
                vec![Event::new(index, read, write).with_interrupt()]
            };
            for event in events {
                unsafe {
                    poller.register(entry.fd, event, PollMode::Oneshot, false)?;
                }
                retained.entries.push((entry.fd, event.writable));
            }
        }
        let deadline = (timeout >= 0)
            .then(|| Instant::now() + std::time::Duration::from_millis(timeout as u64));
        for event in poller.wait_events(deadline)? {
            let entry = &mut entries[event.key];
            if event.readable {
                entry.revents |= entry.events & POLLIN;
                if !matches!(entry.fd, RawFd::Socket(_)) {
                    entry.revents |= entry.events & POLLPRI;
                }
            }
            if event.is_priority() {
                entry.revents |= entry.events & POLLPRI;
            }
            if event.writable {
                entry.revents |= entry.events & POLLOUT;
            }
            if event.is_err() == Some(true) || event.is_interrupt() {
                entry.revents |= POLLERR;
            }
        }
        Ok(entries.iter().filter(|entry| entry.revents != 0).count() as i32)
    };
    match operation() {
        Ok(count) => count,
        Err(error) => {
            unsafe {
                windows_sys::Win32::Foundation::SetLastError(
                    error.raw_os_error().unwrap_or(87) as u32
                );
            }
            -1
        }
    }
}
