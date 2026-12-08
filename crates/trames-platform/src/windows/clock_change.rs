// SPDX-License-Identifier: GPL-3.0-or-later
//! System clock steps delivered to an existing executor wait. Windows Event
//! Log signals an owned event; no callback, message window or timer thread.
use super::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::{io, sync::Arc};
use windows_sys::Win32::{
    Foundation::*,
    System::{EventLog::*, Threading::*},
};

struct Subscription {
    log: EVT_HANDLE,
    event: OwnedFd,
}
// EvtClose runs only after all executor wait leases and the timer itself
// release ownership. TimerFd's object lock serializes notification draining.
impl Drop for Subscription {
    fn drop(&mut self) {
        unsafe {
            EvtClose(self.log);
        }
    }
}
pub struct ClockChange(Arc<Subscription>);
impl ClockChange {
    pub fn new() -> io::Result<Self> {
        let handle = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        let event = unsafe { OwnedFd::from_raw_fd(RawFd::Event(handle as isize)) };
        let channel: Vec<_> = "System\0".encode_utf16().collect();
        // Kernel-General event 1 reports a discontinuous system-time change,
        // including old/new UTC values. Do not treat timezone or rate changes
        // as CLOCK_REALTIME cancellation, or replay historical clock steps.
        let query: Vec<_> =
            "*[System[Provider[@Name='Microsoft-Windows-Kernel-General'] and EventID=1]]\0"
                .encode_utf16()
                .collect();
        let log = unsafe {
            EvtSubscribe(
                0,
                handle,
                channel.as_ptr(),
                query.as_ptr(),
                0,
                std::ptr::null(),
                None,
                EvtSubscribeToFutureEvents,
            )
        };
        if log == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(Arc::new(Subscription { log, event })))
    }
    pub fn lease(&self) -> Arc<dyn Send + Sync> {
        self.0.clone()
    }
    pub fn changed(&self) -> bool {
        let event = self.0.event.as_raw_fd().handle().unwrap() as HANDLE;
        if unsafe { WaitForSingleObject(event, 0) } != WAIT_OBJECT_0 {
            return false;
        }
        // Reset before draining: a notification arriving after the last EvtNext
        // must remain signaled for the next wait rather than get lost.
        unsafe {
            ResetEvent(event);
        }
        let mut changed = false;
        loop {
            let mut events = [0; 16];
            let mut count = 0;
            if unsafe {
                EvtNext(
                    self.0.log,
                    events.len() as u32,
                    events.as_mut_ptr(),
                    0,
                    0,
                    &mut count,
                )
            } == 0
            {
                break;
            }
            for handle in events.into_iter().take(count as usize) {
                unsafe {
                    EvtClose(handle);
                }
                changed = true;
            }
        }
        changed
    }
}
impl AsFd for ClockChange {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.event.as_fd()
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn clock_change_registers_a_native_wait_without_replaying_old_events() {
        let watch = ClockChange::new().unwrap();
        assert!(!watch.changed());
        let lease = watch.lease();
        let fd = watch.as_fd().try_clone_to_owned().unwrap();
        drop(watch);
        let mut fd = crate::pollfd {
            fd: fd.as_raw_fd(),
            events: crate::POLLIN,
            revents: 0,
        };
        assert_eq!(unsafe { crate::poll(&mut fd, 1, 0) }, 0);
        drop(lease);
    }
}
