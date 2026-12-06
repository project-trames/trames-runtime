// SPDX-License-Identifier: GPL-3.0-or-later
//! In-process protocol channels with bounded byte storage and native Win32
//! readiness events. Original byte positions retain ancillary capabilities;
//! numeric handles are never decoded from the guest-controlled wire stream.
use super::fd::{AsFd, AsRawFd, BorrowedFd, ChannelAccess, FromRawFd, OwnedFd, RawFd};
use std::{
    collections::VecDeque,
    io::{self, Read, Write},
    net::Shutdown,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT},
    System::Threading::{CreateEventW, ResetEvent, SetEvent, WaitForSingleObject, INFINITE},
};
const CAPACITY: usize = 64 * 1024;
struct Event(OwnedFd);
impl Event {
    fn new(signaled: bool) -> io::Result<Self> {
        // SAFETY: private manual-reset event with exactly one initial owner.
        let handle =
            unsafe { CreateEventW(std::ptr::null(), 1, i32::from(signaled), std::ptr::null()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(unsafe {
            OwnedFd::from_raw_fd(RawFd::Event(handle as isize))
        }))
    }
    fn raw(&self) -> isize {
        self.0.as_raw_fd().handle().unwrap()
    }
    fn set(&self, signaled: bool) {
        // SAFETY: this original event owner survives the metadata update.
        unsafe {
            if signaled {
                SetEvent(self.raw() as _);
            } else {
                ResetEvent(self.raw() as _);
            }
        }
    }
    fn wait(&self, deadline: Option<Instant>) -> io::Result<()> {
        let timeout = deadline.map_or(INFINITE, |at| {
            let left = at.saturating_duration_since(Instant::now());
            left.as_millis()
                .saturating_add(u128::from(left.subsec_nanos() % 1_000_000 != 0))
                .min(u128::from(INFINITE - 1)) as u32
        });
        match unsafe { WaitForSingleObject(self.raw() as _, timeout) } {
            WAIT_OBJECT_0 => Ok(()),
            WAIT_TIMEOUT => Err(io::ErrorKind::TimedOut.into()),
            _ => Err(io::Error::last_os_error()),
        }
    }
}
struct Flow {
    bytes: VecDeque<u8>,
    written: u64,
    read: u64,
    rights: VecDeque<(u64, Vec<OwnedFd>)>,
    reader_closed: bool,
    writer_closed: bool,
    readable: Arc<Event>,
    writable: Arc<Event>,
    closed: Arc<Event>,
}
impl Flow {
    fn new() -> io::Result<Self> {
        Ok(Self {
            bytes: VecDeque::new(),
            written: 0,
            read: 0,
            rights: VecDeque::new(),
            reader_closed: false,
            writer_closed: false,
            readable: Arc::new(Event::new(false)?),
            writable: Arc::new(Event::new(true)?),
            closed: Arc::new(Event::new(false)?),
        })
    }
    fn close_reader(&mut self) -> VecDeque<(u64, Vec<OwnedFd>)> {
        self.reader_closed = true;
        self.bytes.clear();
        let retired = std::mem::take(&mut self.rights);
        self.writable.set(true);
        retired
    }
    fn close_writer(&mut self) {
        self.writer_closed = true;
        self.readable.set(true);
        self.closed.set(true);
    }
}
struct Endpoint {
    incoming: Arc<Mutex<Flow>>,
    outgoing: Arc<Mutex<Flow>>,
    nonblocking: AtomicBool,
    read_timeout: Mutex<Option<Duration>>,
    write_timeout: Mutex<Option<Duration>>,
}
impl Drop for Endpoint {
    fn drop(&mut self) {
        // Never hold both directional locks; peers may retire concurrently.
        let retired = self.incoming.lock().unwrap().close_reader();
        drop(retired);
        self.outgoing.lock().unwrap().close_writer();
    }
}
#[derive(Clone)]
pub struct UnixStream {
    endpoint: Arc<Endpoint>,
}
impl std::fmt::Debug for UnixStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NativeProtocolChannel")
            .finish_non_exhaustive()
    }
}
impl UnixStream {
    pub fn pair() -> io::Result<(Self, Self)> {
        let a = Arc::new(Mutex::new(Flow::new()?));
        let b = Arc::new(Mutex::new(Flow::new()?));
        let endpoint = |incoming, outgoing| {
            Arc::new(Endpoint {
                incoming,
                outgoing,
                nonblocking: AtomicBool::new(false),
                read_timeout: Mutex::new(None),
                write_timeout: Mutex::new(None),
            })
        };
        Ok((
            Self {
                endpoint: endpoint(a.clone(), b.clone()),
            },
            Self {
                endpoint: endpoint(b, a),
            },
        ))
    }
    pub fn try_clone(&self) -> io::Result<Self> {
        Ok(self.clone())
    }
    pub(crate) fn import(fd: &OwnedFd) -> io::Result<Self> {
        if !matches!(fd.as_raw_fd(), RawFd::Channel { .. }) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        Ok(Self {
            endpoint: fd.resource()?,
        })
    }
    pub fn set_nonblocking(&self, value: bool) -> io::Result<()> {
        self.endpoint.nonblocking.store(value, Ordering::Relaxed);
        Ok(())
    }
    pub fn set_read_timeout(&self, value: Option<Duration>) -> io::Result<()> {
        if value.is_some_and(|timeout| timeout.is_zero()) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        *self.endpoint.read_timeout.lock().unwrap() = value;
        Ok(())
    }
    pub fn set_write_timeout(&self, value: Option<Duration>) -> io::Result<()> {
        if value.is_some_and(|timeout| timeout.is_zero()) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        *self.endpoint.write_timeout.lock().unwrap() = value;
        Ok(())
    }
    pub fn shutdown(&self, how: Shutdown) -> io::Result<()> {
        if matches!(how, Shutdown::Read | Shutdown::Both) {
            let retired = self.endpoint.incoming.lock().unwrap().close_reader();
            drop(retired);
        }
        if matches!(how, Shutdown::Write | Shutdown::Both) {
            self.endpoint.outgoing.lock().unwrap().close_writer();
        }
        Ok(())
    }
    pub(crate) fn close_event(&self) -> RawFd {
        RawFd::Event(self.endpoint.incoming.lock().unwrap().closed.raw())
    }
    pub fn send_owned(&self, bytes: &[u8], fds: &[OwnedFd]) -> io::Result<usize> {
        let borrowed: Vec<_> = fds.iter().map(AsFd::as_fd).collect();
        self.send_borrowed(bytes, &borrowed)
    }
    pub fn send_borrowed(&self, bytes: &[u8], fds: &[BorrowedFd<'_>]) -> io::Result<usize> {
        self.send_message(bytes, fds, false)
    }
    pub fn send_nonblocking(&self, bytes: &[u8], fds: &[BorrowedFd<'_>]) -> io::Result<usize> {
        self.send_message(bytes, fds, true)
    }
    fn send_message(
        &self,
        bytes: &[u8],
        fds: &[BorrowedFd<'_>],
        nonblocking: bool,
    ) -> io::Result<usize> {
        if fds.len() > 28 || bytes.is_empty() && !fds.is_empty() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let deadline = self
            .endpoint
            .write_timeout
            .lock()
            .unwrap()
            .map(|timeout| Instant::now() + timeout);
        loop {
            let mut flow = self.endpoint.outgoing.lock().unwrap();
            if flow.reader_closed || flow.writer_closed {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            if bytes.is_empty() {
                return Ok(0);
            }
            let count = bytes.len().min(CAPACITY - flow.bytes.len());
            if count != 0 {
                let next = flow
                    .written
                    .checked_add(count as u64)
                    .ok_or_else(|| io::Error::other("protocol stream offset exhausted"))?;
                let copies: Vec<_> = fds
                    .iter()
                    .map(|fd| fd.try_clone_to_owned())
                    .collect::<io::Result<_>>()?;
                if !copies.is_empty() {
                    let at = flow.written;
                    flow.rights.push_back((at, copies));
                }
                flow.bytes.extend(&bytes[..count]);
                flow.written = next;
                flow.readable.set(true);
                flow.writable.set(flow.bytes.len() < CAPACITY);
                return Ok(count);
            }
            if nonblocking || self.endpoint.nonblocking.load(Ordering::Relaxed) {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            let ready = flow.writable.clone();
            drop(flow);
            ready.wait(deadline)?;
        }
    }
    pub fn receive(
        &self,
        bytes: &mut [u8],
        fds: Option<&mut VecDeque<OwnedFd>>,
    ) -> io::Result<usize> {
        self.receive_message(bytes, fds, false)
    }
    pub fn receive_nonblocking(
        &self,
        bytes: &mut [u8],
        fds: &mut VecDeque<OwnedFd>,
    ) -> io::Result<usize> {
        self.receive_message(bytes, Some(fds), true)
    }
    fn receive_message(
        &self,
        bytes: &mut [u8],
        mut fds: Option<&mut VecDeque<OwnedFd>>,
        nonblocking: bool,
    ) -> io::Result<usize> {
        let deadline = self
            .endpoint
            .read_timeout
            .lock()
            .unwrap()
            .map(|timeout| Instant::now() + timeout);
        loop {
            let mut flow = self.endpoint.incoming.lock().unwrap();
            if bytes.is_empty() || flow.reader_closed {
                return Ok(0);
            }
            if !flow.bytes.is_empty() {
                let mut count = bytes.len().min(flow.bytes.len());
                if fds.is_some() {
                    let mut descriptors = 0;
                    for (at, rights) in &flow.rights {
                        if descriptors + rights.len() > 28 {
                            count = count.min(
                                usize::try_from(at.saturating_sub(flow.read)).unwrap_or(usize::MAX),
                            );
                            break;
                        }
                        descriptors += rights.len();
                    }
                }
                for byte in &mut bytes[..count] {
                    *byte = flow.bytes.pop_front().unwrap();
                }
                flow.read += count as u64;
                let mut retired = Vec::new();
                while flow.rights.front().is_some_and(|(at, _)| *at < flow.read) {
                    let (_, rights) = flow.rights.pop_front().unwrap();
                    if let Some(output) = fds.as_mut() {
                        output.extend(rights);
                    } else {
                        retired.extend(rights);
                    }
                }
                flow.readable
                    .set(!flow.bytes.is_empty() || flow.writer_closed);
                flow.writable.set(true);
                drop(flow);
                drop(retired);
                return Ok(count);
            }
            if flow.writer_closed {
                return Ok(0);
            }
            if nonblocking || self.endpoint.nonblocking.load(Ordering::Relaxed) {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            let ready = flow.readable.clone();
            drop(flow);
            ready.wait(deadline)?;
        }
    }
}
impl AsFd for UnixStream {
    fn as_fd(&self) -> BorrowedFd<'_> {
        let read = self.endpoint.incoming.lock().unwrap().readable.raw();
        let write = self.endpoint.outgoing.lock().unwrap().writable.raw();
        // SAFETY: both original events are retained by this endpoint, including
        // clones handed to readiness subscriptions and ancillary capability owners.
        unsafe {
            BorrowedFd::retained(
                RawFd::Channel {
                    read,
                    write,
                    access: ChannelAccess::Duplex,
                },
                &self.endpoint,
            )
        }
    }
}
impl AsRawFd for UnixStream {
    fn as_raw_fd(&self) -> RawFd {
        self.as_fd().as_raw_fd()
    }
}
impl Read for UnixStream {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        self.receive(bytes, None)
    }
}
impl Read for &UnixStream {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        self.receive(bytes, None)
    }
}
impl Write for UnixStream {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.send_borrowed(bytes, &[])
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
impl Write for &UnixStream {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.send_borrowed(bytes, &[])
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
