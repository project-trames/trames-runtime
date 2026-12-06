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
            RawFd::Socket(_) | RawFd::PipeRead(_) | RawFd::PipeWrite(_) => {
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
                let handle = unsafe { BorrowedHandle::borrow_raw(fd.handle()? as _) };
                if rearm {
                    self.0.modify_waitable(handle, event, mode)
                } else {
                    unsafe { self.0.add_waitable(&handle, event, mode) }
                }
            }
        }
    }
    pub fn remove(&self, fd: RawFd, _: bool) {
        match fd {
            RawFd::Socket(_) | RawFd::PipeRead(_) | RawFd::PipeWrite(_) => {
                if let Ok(raw) = fd.socket() {
                    let socket = unsafe {
                        BorrowedSocket::borrow_raw(raw.try_into().expect("native SOCKET width"))
                    };
                    let _ = self.0.delete(socket);
                }
            }
            _ => {
                if let Ok(raw) = fd.handle() {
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
/// # Safety
/// The entries are a valid exclusive array for the duration; every source is
/// retained by its original caller. All transient registrations are removed
/// before returning, including on any setup/wait error.
pub unsafe fn poll(fds: *mut pollfd, count: nfds_t, timeout: i32) -> i32 {
    let operation = || -> io::Result<i32> {
        let entries = unsafe { std::slice::from_raw_parts_mut(fds, count) };
        let poller = Poller::empty()?;
        struct Registrations<'a> {
            poller: &'a Poller,
            entries: Vec<RawFd>,
        }
        impl Drop for Registrations<'_> {
            fn drop(&mut self) {
                for fd in &self.entries {
                    self.poller.remove(*fd, false);
                }
            }
        }
        let mut retained = Registrations {
            poller: &poller,
            entries: Vec::new(),
        };
        for (index, entry) in entries.iter_mut().enumerate() {
            entry.revents = 0;
            if entry.fd == -1 {
                continue;
            }
            let event = Event::new(
                index,
                entry.events & (POLLIN | POLLPRI) != 0,
                entry.events & POLLOUT != 0,
            )
            .with_interrupt();
            unsafe {
                poller.register(entry.fd, event, PollMode::Oneshot, false)?;
            }
            retained.entries.push(entry.fd);
        }
        let deadline = (timeout >= 0)
            .then(|| Instant::now() + std::time::Duration::from_millis(timeout as u64));
        for event in poller.wait_events(deadline)? {
            let entry = &mut entries[event.key];
            entry.revents |= if event.readable {
                entry.events & POLLIN
            } else {
                0
            };
            entry.revents |= if event.writable {
                entry.events & POLLOUT
            } else {
                0
            };
            if event.is_err() == Some(true) || event.is_interrupt() {
                entry.revents |= POLLERR;
            }
        }
        Ok(entries.iter().filter(|entry| entry.revents != 0).count() as i32)
    };
    match operation() {
        Ok(count) => count,
        Err(error) => {
            // Preserve the native Win32/Winsock error for std::io::Error decoding.
            unsafe {
                windows_sys::Win32::Foundation::SetLastError(
                    error.raw_os_error().unwrap_or(87) as u32
                )
            };
            -1
        }
    }
}
