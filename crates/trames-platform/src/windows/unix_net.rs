// SPDX-License-Identifier: GPL-3.0-or-later
//! In-process protocol streams over native nonblocking Winsock connections.
//! Ancillary capabilities travel through the original pair's byte-positioned
//! queue, not as numeric handles in a guest-controlled byte stream. Windows has
//! no SCM_RIGHTS: this explicit same-process path duplicates native owners.
use super::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::{
    collections::VecDeque,
    io::{self, Read, Write},
    net::{Shutdown, TcpListener, TcpStream},
    os::windows::io::AsRawSocket,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use windows_sys::Win32::Networking::WinSock::{WSAPoll, POLLRDNORM, POLLWRNORM, WSAPOLLFD};
use windows_sys::Win32::System::Threading::{CreateEventW, SetEvent, WaitForSingleObject};

struct Flow {
    written: u64,
    read: u64,
    rights: VecDeque<(u64, Vec<OwnedFd>)>,
    closed: bool,
    closed_event: OwnedFd,
}
impl Flow {
    fn new() -> io::Result<Self> {
        // SAFETY: private manual-reset event; ownership is transferred once.
        let event = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        if event.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            written: 0,
            read: 0,
            rights: VecDeque::new(),
            closed: false,
            closed_event: unsafe { OwnedFd::from_raw_fd(RawFd::Event(event as isize)) },
        })
    }
    fn signal_close(&self) {
        // SAFETY: the original flow retains the event through this operation.
        unsafe { SetEvent(self.closed_event.as_raw_fd().handle().unwrap() as _) };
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
        {
            let mut incoming = self.incoming.lock().unwrap();
            incoming.closed = true;
            incoming.rights.clear();
        }
        // Do not hold both directional locks: endpoints may retire together.
        self.outgoing.lock().unwrap().signal_close();
    }
}
pub struct UnixStream {
    stream: TcpStream,
    endpoint: Arc<Endpoint>,
}
impl std::fmt::Debug for UnixStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NativeProtocolStream")
            .field("socket", &self.stream.as_raw_socket())
            .finish()
    }
}
impl UnixStream {
    pub fn pair() -> io::Result<(Self, Self)> {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))?;
        let left = TcpStream::connect(listener.local_addr()?)?;
        let peer = left.local_addr()?;
        let right = loop {
            let (stream, address) = listener.accept()?;
            if address == peer {
                break stream;
            }
            // An unrelated local connection has no access to pair capabilities.
        };
        left.set_nodelay(true)?;
        right.set_nodelay(true)?;
        left.set_nonblocking(true)?;
        right.set_nonblocking(true)?;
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
                stream: left,
                endpoint: endpoint(a.clone(), b.clone()),
            },
            Self {
                stream: right,
                endpoint: endpoint(b, a),
            },
        ))
    }
    pub fn try_clone(&self) -> io::Result<Self> {
        Ok(Self {
            stream: self.stream.try_clone()?,
            endpoint: self.endpoint.clone(),
        })
    }
    pub fn set_nonblocking(&self, value: bool) -> io::Result<()> {
        self.endpoint.nonblocking.store(value, Ordering::Relaxed);
        Ok(())
    }
    pub fn set_read_timeout(&self, value: Option<Duration>) -> io::Result<()> {
        *self.endpoint.read_timeout.lock().unwrap() = value;
        Ok(())
    }
    pub fn set_write_timeout(&self, value: Option<Duration>) -> io::Result<()> {
        *self.endpoint.write_timeout.lock().unwrap() = value;
        Ok(())
    }
    pub fn shutdown(&self, how: Shutdown) -> io::Result<()> {
        self.stream.shutdown(how)?;
        if matches!(how, Shutdown::Read | Shutdown::Both) {
            let mut incoming = self.endpoint.incoming.lock().unwrap();
            incoming.closed = true;
            incoming.rights.clear();
        }
        if matches!(how, Shutdown::Write | Shutdown::Both) {
            self.endpoint.outgoing.lock().unwrap().signal_close();
        }
        Ok(())
    }
    pub(crate) fn close_event(&self) -> RawFd {
        self.endpoint
            .incoming
            .lock()
            .unwrap()
            .closed_event
            .as_raw_fd()
    }
    fn wait(&self, write: bool, deadline: Option<Instant>) -> io::Result<()> {
        let timeout = deadline.map_or(-1, |at| {
            let left = at.saturating_duration_since(Instant::now());
            left.as_millis()
                .saturating_add(u128::from(!left.is_zero()))
                .min(i32::MAX as u128) as i32
        });
        let mut fd = WSAPOLLFD {
            fd: self
                .stream
                .as_raw_socket()
                .try_into()
                .expect("native socket width"),
            events: if write { POLLWRNORM } else { POLLRDNORM },
            revents: 0,
        };
        // SAFETY: this stream retains its original socket through the wait.
        let result = unsafe { WSAPoll(&mut fd, 1, timeout) };
        if result < 0 {
            return Err(super::fd::socket_error());
        }
        if result == 0 {
            return Err(io::ErrorKind::TimedOut.into());
        }
        Ok(())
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
            if flow.closed {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            if flow.written.checked_add(bytes.len() as u64).is_none() {
                return Err(io::Error::other("protocol stream offset exhausted"));
            }
            let copies: Vec<_> = fds
                .iter()
                .map(|fd| fd.try_clone_to_owned())
                .collect::<io::Result<_>>()?;
            match (&self.stream).write(bytes) {
                Ok(count) => {
                    if count > 0 && !copies.is_empty() {
                        let at = flow.written;
                        flow.rights.push_back((at, copies));
                    }
                    flow.written += count as u64;
                    return Ok(count);
                }
                Err(error)
                    if error.kind() == io::ErrorKind::WouldBlock
                        && !nonblocking
                        && !self.endpoint.nonblocking.load(Ordering::Relaxed) =>
                {
                    drop(flow);
                    self.wait(true, deadline)?;
                }
                Err(error) => return Err(error),
            }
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
            // Native TCP FIN delivery can lag the final local owner. The
            // original capability queue already knows whether every published
            // byte was consumed; preserve immediate EOF after that point.
            if bytes.is_empty()
                || flow.read == flow.written
                    && unsafe {
                        WaitForSingleObject(flow.closed_event.as_raw_fd().handle()? as _, 0)
                    } == windows_sys::Win32::Foundation::WAIT_OBJECT_0
            {
                return Ok(0);
            }
            if flow.read.checked_add(bytes.len() as u64).is_none() {
                return Err(io::Error::other("protocol stream offset exhausted"));
            }
            let mut limit = bytes.len();
            if fds.is_some() {
                let mut descriptors = 0;
                for (at, rights) in &flow.rights {
                    if descriptors + rights.len() > 28 {
                        limit = limit.min(
                            usize::try_from(at.saturating_sub(flow.read)).unwrap_or(usize::MAX),
                        );
                        break;
                    }
                    descriptors += rights.len();
                }
            }
            match (&self.stream).read(&mut bytes[..limit]) {
                Ok(count) => {
                    flow.read += count as u64;
                    while flow.rights.front().is_some_and(|(at, _)| *at < flow.read) {
                        let (_, rights) = flow.rights.pop_front().unwrap();
                        if let Some(output) = fds.as_mut() {
                            output.extend(rights);
                        }
                    }
                    return Ok(count);
                }
                Err(error)
                    if error.kind() == io::ErrorKind::WouldBlock
                        && !nonblocking
                        && !self.endpoint.nonblocking.load(Ordering::Relaxed) =>
                {
                    drop(flow);
                    self.wait(false, deadline)?;
                }
                Err(error) => return Err(error),
            }
        }
    }
    pub(crate) fn into_socket(self) -> TcpStream {
        self.stream
    }
}
impl AsFd for UnixStream {
    fn as_fd(&self) -> BorrowedFd<'_> {
        // SAFETY: socket and protocol metadata have the same original owner.
        unsafe { BorrowedFd::retained(self.stream.as_raw_fd(), &self.endpoint) }
    }
}
impl AsRawFd for UnixStream {
    fn as_raw_fd(&self) -> RawFd {
        self.stream.as_raw_fd()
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
        self.send_owned(bytes, &[])
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
impl Write for &UnixStream {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.send_owned(bytes, &[])
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
