//! Executor-independent, single-owner async I/O. No runtime or background
//! tasks are required. The caller provides a readiness source and clock.
//!
//! Use [Stack] for one stream at a time, or [Driver] for existing tables
//! and multiplexed operations. Enable `dns` to add `Stack::connect_host`.
//!
//! The driver exchanges a bounded batch, then tries the requested operation.
//! A ready operation gets a final exchange to flush writes and window updates.
//! An operation can finish with data still queued for transmission. Continue
//! driving the interface, or wait for TCP acknowledgements with
//! [`Driver::drain_tcp`]. Independent connections can be multiplexed with
//! [`Driver::until`] in the same task.
//!
//! Pending single reads and writes have not consumed application data. Dropping
//! one cancels the readiness registration. It does not rewind network input,
//! abort a connection or discard outstanding output.
//!
//! ```
//! use trames_tcpip_core::{asynchronous::{AsyncDevice, Driver, Result},
//!     iface::SocketHandle, time::Instant};
//!
//! async fn echo_one<D: AsyncDevice>(
//!     driver: &mut Driver<'_, '_, D>, socket: SocketHandle, deadline: Instant,
//! ) -> Result<()> {
//!     let (bytes, meta) = driver.recv_from(socket, Some(deadline)).await?;
//!     driver.send_to(socket, &bytes, meta.endpoint, Some(deadline)).await
//! }
//! ```
mod stack;
use crate::{
    device::Device,
    iface::{Interface, NextPoll, SocketHandle, SocketSet},
    socket::{tcp, udp},
    time::Instant,
    wire,
};
use alloc::vec::Vec;
use core::{
    future::poll_fn,
    net::SocketAddr,
    task::{Context, Poll},
};
pub use stack::{Stack, StackBuilder, StackError, TcpListener, TcpStream, UdpSocket, WriteError};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Interest {
    /// True when the interface owns a retained transmit. Wait for the
    /// device to accept output, otherwise wait for inbound data.
    pub writable: bool,
    /// The earlier of the operation and protocol deadlines. None means
    /// there is no timer. Merge any device-specific deadlines here.
    pub deadline: Option<Instant>,
}

/// Supply a monotonic clock and a single replaceable, level-triggered
/// registration. Registration must check readiness again before returning
/// Pending, including events arriving between the last poll and registration.
/// Retain only the latest waker. The adapter owns no executor or thread.
pub trait AsyncDevice: Device {
    fn now(&self) -> Instant;
    /// Optional link work, such as advancing a DHCP client.
    fn prepare(&mut self, _iface: &mut Interface) {}
    fn poll_wait(&mut self, cx: &mut Context<'_>, interest: Interest) -> Poll<()>;
    /// Remove the registration and any associated timer, idempotently.
    fn cancel_wait(&mut self);
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum Error {
    /// The operation's absolute deadline elapsed. The socket is still live.
    Timeout,
    /// Stale, absent or mismatched socket handle.
    InvalidSocket,
    Closed,
    Connection(tcp::Failure),
    Datagram(udp::SendError),
    Packet(wire::Error),
}
pub type Result<T> = core::result::Result<T, Error>;

struct Registration<'a, D: AsyncDevice> {
    device: &'a mut D,
    armed: bool,
}
impl<D: AsyncDevice> Drop for Registration<'_, D> {
    fn drop(&mut self) {
        if self.armed {
            self.device.cancel_wait();
        }
    }
}

/// Borrows an existing interface, storage and device for one owner.
pub struct Driver<'a, 'storage, D: AsyncDevice> {
    pub interface: &'a mut Interface,
    pub sockets: &'a mut SocketSet<'storage>,
    pub device: &'a mut D,
}
impl<'a, 'storage, D: AsyncDevice> Driver<'a, 'storage, D> {
    pub fn new(
        interface: &'a mut Interface,
        sockets: &'a mut SocketSet<'storage>,
        device: &'a mut D,
    ) -> Self {
        Self {
            interface,
            sockets,
            device,
        }
    }

    /// Try a nonblocking operation after each protocol turn. The callback
    /// receives the current time, device MTU and all sockets. Return Pending
    /// only if it is safe to retry. Ready wins a tie with the deadline.
    pub async fn until<T>(
        &mut self,
        deadline: Option<Instant>,
        mut op: impl FnMut(Instant, usize, &mut SocketSet<'storage>) -> Poll<Result<T>>,
    ) -> Result<T> {
        self.drive(deadline, |now, mtu, _, sockets| {
            (op(now, mtu, sockets), None)
        })
        .await
    }
    // Resolver and transport timers share one readiness registration.
    async fn drive<T, E: From<Error>>(
        &mut self,
        deadline: Option<Instant>,
        mut op: impl FnMut(
            Instant,
            usize,
            &mut Interface,
            &mut SocketSet<'storage>,
        ) -> (Poll<core::result::Result<T, E>>, Option<Instant>),
    ) -> core::result::Result<T, E> {
        let mut registration = Registration {
            device: &mut *self.device,
            armed: false,
        };
        let sockets = &mut *self.sockets;
        let interface = &mut *self.interface;
        poll_fn(|cx| {
            let device = &mut *registration.device;
            device.prepare(interface);
            let now = device.now();
            let progress = interface.poll(now, device, sockets);
            let (value, timer) = op(now, device.mtu(), interface, sockets);
            if let Poll::Ready(value) = value {
                if !progress.blocked {
                    interface.poll(device.now(), device, sockets);
                }
                return Poll::Ready(value);
            }
            let now = device.now();
            if deadline.is_some_and(|d| now >= d) {
                return Poll::Ready(Err(Error::Timeout.into()));
            }
            // A retained packet makes Interface::poll_at report 'now' even
            // when the driver has no TX credit. Only writability or the user
            // timeout should resume that path. Avoid a self-wake loop.
            let next = match progress.next_poll() {
                NextPoll::WaitForDevice => deadline,
                NextPoll::Yield => Some(now),
                NextPoll::CheckDeadline => interface
                    .poll_at(now, sockets)
                    .into_iter()
                    .chain(timer)
                    .chain(deadline)
                    .min(),
            };
            if next.is_some_and(|at| at <= now) {
                cx.waker().wake_by_ref();
            } else {
                registration.armed = true;
                if device
                    .poll_wait(
                        cx,
                        Interest {
                            writable: progress.blocked,
                            deadline: next,
                        },
                    )
                    .is_ready()
                {
                    // A racing event was observed at registration. Yield to
                    // other tasks before starting the next bounded batch.
                    cx.waker().wake_by_ref();
                }
            }
            Poll::Pending
        })
        .await
    }
    /// Wait for completion of a previously initiated active open.
    pub async fn connected(&mut self, h: SocketHandle, deadline: Option<Instant>) -> Result<()> {
        self.until(deadline, |_, _, s| {
            let t = s.try_get::<tcp::Socket>(h).ok_or(Error::InvalidSocket)?;
            if let Some(f) = t.failure() {
                return Poll::Ready(Err(Error::Connection(f)));
            }
            match t.state() {
                tcp::State::Established | tcp::State::CloseWait => Poll::Ready(Ok(())),
                tcp::State::SynSent | tcp::State::SynReceived => Poll::Pending,
                _ => Poll::Ready(Err(Error::Closed)),
            }
        })
        .await
    }
    /// Wait for and remove one completed passive open from its accept queue.
    /// The returned pair is (local, remote). The slot remains the live stream.
    pub async fn accept(
        &mut self,
        h: SocketHandle,
        deadline: Option<Instant>,
    ) -> Result<(SocketAddr, SocketAddr)> {
        self.until(deadline, |_, _, s| {
            let t = s
                .try_get_mut::<tcp::Socket>(h)
                .ok_or(Error::InvalidSocket)?;
            if let Some(endpoints) = t.accept_endpoints() {
                t.leave_accept_queue();
                return Poll::Ready(Ok(endpoints));
            }
            if let Some(f) = t.failure() {
                return Poll::Ready(Err(Error::Connection(f)));
            }
            if t.state() == tcp::State::Closed {
                Poll::Ready(Err(Error::Closed))
            } else {
                Poll::Pending
            }
        })
        .await
    }
    /// Read an available prefix. A successful empty read on a nonempty
    /// buffer signals EOF after all previously received data is consumed.
    pub async fn read(
        &mut self,
        h: SocketHandle,
        buf: &mut [u8],
        deadline: Option<Instant>,
    ) -> Result<usize> {
        self.until(deadline, |_, _, s| {
            let t = s
                .try_get_mut::<tcp::Socket>(h)
                .ok_or(Error::InvalidSocket)?;
            if buf.is_empty() || t.can_recv() {
                return Poll::Ready(t.recv_slice(buf).map_err(Error::Packet));
            }
            if let Some(f) = t.failure() {
                return Poll::Ready(Err(Error::Connection(f)));
            }
            match t.state() {
                tcp::State::Listen => Poll::Ready(Err(Error::InvalidSocket)),
                tcp::State::SynSent | tcp::State::SynReceived => Poll::Pending,
                _ if t.may_recv() => Poll::Pending,
                _ => Poll::Ready(Ok(0)),
            }
        })
        .await
    }
    /// Enqueue a prefix exactly once. The caller retains any unsent suffix.
    pub async fn write(
        &mut self,
        h: SocketHandle,
        buf: &[u8],
        deadline: Option<Instant>,
    ) -> Result<usize> {
        self.until(deadline, |_, _, s| {
            let t = s
                .try_get_mut::<tcp::Socket>(h)
                .ok_or(Error::InvalidSocket)?;
            if let Some(f) = t.failure() {
                return Poll::Ready(Err(Error::Connection(f)));
            }
            if matches!(t.state(), tcp::State::SynSent | tcp::State::SynReceived) {
                return Poll::Pending;
            }
            if !t.may_send() {
                return Poll::Ready(Err(Error::Closed));
            }
            if !t.can_send() && !buf.is_empty() {
                return Poll::Pending;
            }
            Poll::Ready(t.send_slice(buf).map_err(Error::Packet))
        })
        .await
    }
    /// Wait until the peer cumulatively acknowledges all queued TCP bytes.
    pub async fn drain_tcp(&mut self, h: SocketHandle, deadline: Option<Instant>) -> Result<()> {
        self.until(deadline, |_, _, s| {
            let t = s.try_get::<tcp::Socket>(h).ok_or(Error::InvalidSocket)?;
            if let Some(f) = t.failure() {
                return Poll::Ready(Err(Error::Connection(f)));
            }
            if t.send_queue() == 0 {
                Poll::Ready(Ok(()))
            } else {
                Poll::Pending
            }
        })
        .await
    }
    pub async fn recv_from(
        &mut self,
        h: SocketHandle,
        deadline: Option<Instant>,
    ) -> Result<(Vec<u8>, udp::UdpMetadata)> {
        self.until(deadline, |_, _, s| {
            if !s
                .try_get::<udp::Socket>(h)
                .ok_or(Error::InvalidSocket)?
                .can_recv()
            {
                return Poll::Pending;
            }
            Poll::Ready(s.recv_udp(h).map_err(Error::Packet))
        })
        .await
    }
    pub async fn send_to(
        &mut self,
        h: SocketHandle,
        buf: &[u8],
        target: impl Into<udp::UdpMetadata>,
        deadline: Option<Instant>,
    ) -> Result<()> {
        let target = target.into();
        self.until(deadline, |now, mtu, s| {
            let u = s
                .try_get_mut::<udp::Socket>(h)
                .ok_or(Error::InvalidSocket)?;
            match u.send_slice_at(buf, target, now, mtu) {
                Err(udp::SendError::BufferFull)
                    if u.packet_send_capacity() != 0 && buf.len() <= u.payload_send_capacity() =>
                {
                    Poll::Pending
                }
                result => Poll::Ready(result.map_err(Error::Datagram)),
            }
        })
        .await
    }
}
