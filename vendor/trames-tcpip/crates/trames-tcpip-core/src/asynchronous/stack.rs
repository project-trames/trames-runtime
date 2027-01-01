//! Single-owner convenience layer over the same Driver and IP device.
use super::{AsyncDevice, Driver, Error, Result};
#[cfg(feature = "dns")]
use crate::dns;
use crate::{
    iface::{Config, Interface, IpCidr, Progress, SocketHandle, SocketResources, SocketSet},
    socket::{
        tcp::{self, BufferBudget},
        udp,
    },
    storage::PacketQueue,
    time::{Duration, Instant},
};
use alloc::vec::Vec;
use core::{fmt, net::SocketAddr, task::Poll};
#[cfg(feature = "dns")]
mod resolve;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum StackError {
    NoSocket,
    NoPort,
    InvalidPort,
    InvalidBudget,
    Connect(tcp::ConnectError),
    Io(Error),
    #[cfg(feature = "dns")]
    Resolve(dns::ConnectError),
}
impl From<Error> for StackError {
    fn from(e: Error) -> Self {
        Self::Io(e)
    }
}
impl fmt::Display for StackError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoSocket => f.write_str("socket table full"),
            Self::NoPort => f.write_str("no available TCP source port"),
            Self::InvalidPort => f.write_str("port must be nonzero"),
            Self::InvalidBudget => f.write_str("initial TCP budgets must be nonzero"),
            Self::Connect(e) => e.fmt(f),
            Self::Io(e) => e.fmt(f),
            #[cfg(feature = "dns")]
            Self::Resolve(e) => e.fmt(f),
        }
    }
}
impl core::error::Error for StackError {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            Self::Connect(e) => Some(e),
            Self::Io(e) => Some(e),
            #[cfg(feature = "dns")]
            Self::Resolve(e) => Some(e),
            _ => None,
        }
    }
}
type Open<T> = core::result::Result<T, StackError>;

/// Bytes already accepted locally before a write-all operation failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct WriteError {
    pub written: usize,
    pub error: Error,
}
impl fmt::Display for WriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "TCP write stopped after {} bytes: {}",
            self.written, self.error
        )
    }
}
impl core::error::Error for WriteError {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        Some(&self.error)
    }
}

/// A single IP endpoint. Each stream or listener borrows the stack exclusively.
/// For simultaneous streams use [Driver::until] or independent TCP queues.
/// No task runs between operations. Call [Self::poll] to advance idle work.
///
/// ```
/// use trames_tcpip_core::{asynchronous::{AsyncDevice, Stack}, iface::IpCidr};
/// use core::{net::SocketAddr, time::Duration};
///
/// async fn send<D: AsyncDevice>(device: D, random: fn() -> u16, local: IpCidr,
///     peer: SocketAddr) -> Result<(), Box<dyn std::error::Error>> {
///     let mut stack = Stack::builder(device, random)
///         .address(local)
///         .timeout(Duration::from_secs(10))
///         .build()?;
///     let mut stream = stack.connect(peer).await?;
///     stream.write_all(b"hello").await?;
///     stream.shutdown().await?;
///     Ok(())
/// }
/// ```
pub struct Stack<D: AsyncDevice> {
    device: D,
    iface: Interface,
    sockets: SocketSet<'static>,
    random: fn() -> u16,
    buffers: [BufferBudget; 2],
    timeout: Option<Duration>,
    closing: Vec<(SocketHandle, Instant)>,
    #[cfg(feature = "dns")]
    resolver: Option<dns::Resolver>,
}

/// Configures one [Stack]. The IP device supplies routing and link handling.
#[must_use]
pub struct StackBuilder<D: AsyncDevice> {
    stack: Stack<D>,
    #[cfg(feature = "dns")]
    servers: Vec<core::net::IpAddr>,
}
impl<D: AsyncDevice> StackBuilder<D> {
    pub fn address(mut self, addr: IpCidr) -> Self {
        self.stack.iface.update_ip_addrs(|v| v.push(addr));
        self
    }
    /// Maximum occupied slots, including DNS and closing transports.
    pub fn socket_limit(mut self, n: usize) -> Self {
        self.stack.sockets.set_socket_limit(Some(n));
        self
    }
    /// Defaults to 64 KiB fixed per direction.
    pub fn tcp_buffers(mut self, rx: BufferBudget, tx: BufferBudget) -> Self {
        self.stack.buffers = [rx, tx];
        self
    }
    /// One timeout for each operation, including all partial writes in write_all.
    pub fn timeout(mut self, d: Duration) -> Self {
        self.stack.timeout = Some(d);
        self
    }
    #[cfg(feature = "dns")]
    pub fn dns(mut self, server: core::net::IpAddr) -> Self {
        self.servers.push(server);
        self
    }
    pub fn build(self) -> Open<Stack<D>> {
        let stack = self.stack;
        if stack.buffers.iter().any(|b| b.initial_bytes() == 0) {
            return Err(StackError::InvalidBudget);
        }
        #[cfg(feature = "dns")]
        let stack = {
            let mut stack = stack;
            if !self.servers.is_empty() {
                stack.resolver = Some(
                    dns::Resolver::new(dns::Config::from_servers(&self.servers))
                        .map_err(|e| StackError::Resolve(dns::ConnectError::Dns(e)))?,
                );
            }
            stack
        };
        Ok(stack)
    }
}

impl<D: AsyncDevice> Stack<D> {
    /// Supply fresh cryptographic randomness for the interface key, seed,
    /// ephemeral ports and DNS identifiers. Never use a fixed seed on a live link.
    pub fn builder(device: D, random: fn() -> u16) -> StackBuilder<D> {
        let mut key = [0; 16];
        let mut seed = [0; 8];
        for chunk in key
            .as_chunks_mut::<2>()
            .0
            .iter_mut()
            .chain(seed.as_chunks_mut::<2>().0)
        {
            *chunk = random().to_ne_bytes();
        }
        let config = Config {
            random_seed: u64::from_ne_bytes(seed),
            ..Config::default()
        };
        let iface = Interface::new_with_isn_key(config, device.now(), key);
        StackBuilder {
            stack: Self {
                device,
                iface,
                sockets: SocketSet::new(Vec::new()),
                random,
                buffers: [BufferBudget::fixed(65536); 2],
                timeout: None,
                closing: Vec::new(),
                #[cfg(feature = "dns")]
                resolver: None,
            },
            #[cfg(feature = "dns")]
            servers: Vec::new(),
        }
    }
    fn deadline(&self) -> Option<Instant> {
        self.timeout.map(|d| self.device.now() + d)
    }
    fn driver(&mut self) -> Driver<'_, 'static, D> {
        Driver::new(&mut self.iface, &mut self.sockets, &mut self.device)
    }
    /// Recover the driver components. The caller assumes responsibility for
    /// all remaining sockets, including closing and TIME_WAIT transports.
    pub fn into_parts(self) -> (D, Interface, SocketSet<'static>) {
        (self.device, self.iface, self.sockets)
    }
    pub fn resources(&self) -> SocketResources {
        self.sockets.resources()
    }
    /// Retain TIME_WAIT for the protocol's own timer. Bound abandoned
    /// half-closes even when the remote peer never sends a FIN.
    fn reap(&mut self) {
        let now = self.device.now();
        self.closing.retain(|&(h, until)| {
            let state = self.sockets.get::<tcp::Socket>(h).state();
            if state == tcp::State::Closed || (now >= until && state != tcp::State::TimeWait) {
                self.sockets.remove(h);
                false
            } else {
                true
            }
        });
    }
    /// Run a bounded batch, for example after dropping a stream.
    pub fn poll(&mut self) -> Progress {
        self.device.prepare(&mut self.iface);
        let result = self
            .iface
            .poll(self.device.now(), &mut self.device, &mut self.sockets);
        self.reap();
        result
    }
    /// Next timer for idle work. Observe device backpressure before rearming.
    pub fn poll_at(&mut self) -> Option<Instant> {
        let now = self.device.now();
        self.iface
            .poll_at(now, &mut self.sockets)
            .into_iter()
            .chain(self.closing.iter().filter_map(|&(h, t)| {
                (self.sockets.get::<tcp::Socket>(h).state() != tcp::State::TimeWait).then_some(t)
            }))
            .min()
    }
    fn prepare(&mut self) -> Open<()> {
        self.device.prepare(&mut self.iface);
        // Never consume pending input before installing a passive slot.
        self.reap();
        if !self.sockets.has_room() {
            return Err(StackError::NoSocket);
        }
        Ok(())
    }
    fn tcp(&self) -> tcp::Socket {
        tcp::Socket::with_buffer_budgets(self.buffers[0], self.buffers[1])
    }
    /// Open an IP endpoint using an unused ephemeral source port. Cancelling
    /// the future removes its socket. Already submitted packets cannot be recalled.
    pub async fn connect(&mut self, peer: SocketAddr) -> Open<TcpStream<'_, D>> {
        if peer.port() == 0 {
            return Err(StackError::InvalidPort);
        }
        self.prepare()?;
        let port = self
            .sockets
            .ephemeral_port(true, (self.random)())
            .ok_or(StackError::NoPort)?;
        let mut tcp = self.tcp();
        tcp.try_connect(self.iface.context(), peer, port)
            .map_err(StackError::Connect)?;
        let h = self.sockets.add(tcp);
        let deadline = self.deadline();
        let mut pending = Slot {
            stack: self,
            h,
            connected: false,
        };
        pending.stack.driver().connected(h, deadline).await?;
        pending.connected = true;
        Ok(TcpStream { slot: pending })
    }
    /// One pending connection. When capacity permits, rearm as soon as
    /// accept succeeds so the next handshake can overlap the current stream.
    pub fn listen(&mut self, local: SocketAddr) -> Open<TcpListener<'_, D>> {
        let h = self.passive(local)?;
        Ok(TcpListener {
            stack: self,
            local,
            pending: Some(h),
        })
    }
    fn passive(&mut self, local: SocketAddr) -> Open<SocketHandle> {
        if local.port() == 0 {
            return Err(StackError::InvalidPort);
        }
        self.prepare()?;
        let mut tcp = self.tcp();
        tcp.listen_queued(local, 1).map_err(Error::Packet)?;
        Ok(self.sockets.add(tcp))
    }
    /// Bind a UDP endpoint with 32 datagrams and 64 KiB per direction.
    pub fn bind_udp(&mut self, local: SocketAddr) -> Open<UdpSocket<'_, D>> {
        if local.port() == 0 {
            return Err(StackError::InvalidPort);
        }
        self.prepare()?;
        let mut udp = udp::Socket::new(PacketQueue::new(32, 65536), PacketQueue::new(32, 65536));
        udp.bind(local).map_err(Error::Packet)?;
        let h = self.sockets.add(udp);
        Ok(UdpSocket {
            slot: Slot {
                stack: self,
                h,
                connected: false,
            },
        })
    }
}

// Pending opens and datagrams are removed on cancellation. A connected
// stream transfers its slot to the stack's closing list before dropping.
struct Slot<'a, D: AsyncDevice> {
    stack: &'a mut Stack<D>,
    h: SocketHandle,
    connected: bool,
}
impl<D: AsyncDevice> Drop for Slot<'_, D> {
    fn drop(&mut self) {
        if self.connected {
            self.stack
                .sockets
                .get_mut::<tcp::Socket>(self.h)
                .close_final();
            self.stack
                .closing
                .push((self.h, self.stack.device.now() + Duration::from_secs(60)));
        } else {
            self.stack.sockets.remove(self.h);
        }
    }
}

/// Serial TCP listener. Cancelling an accept retains its pending handshake.
pub struct TcpListener<'a, D: AsyncDevice> {
    stack: &'a mut Stack<D>,
    local: SocketAddr,
    pending: Option<SocketHandle>,
}
impl<D: AsyncDevice> TcpListener<'_, D> {
    pub async fn accept(&mut self) -> Open<(TcpStream<'_, D>, SocketAddr)> {
        let h = match self.pending {
            Some(h) => h,
            None => {
                let h = self.stack.passive(self.local)?;
                self.pending = Some(h);
                h
            }
        };
        let deadline = self.stack.deadline();
        let result = self.stack.driver().accept(h, deadline).await;
        match result {
            Ok((_, peer)) => {
                self.pending = self.stack.passive(self.local).ok();
                Ok((
                    TcpStream {
                        slot: Slot {
                            stack: self.stack,
                            h,
                            connected: true,
                        },
                    },
                    peer,
                ))
            }
            Err(e) => {
                if e != Error::Timeout {
                    self.stack.sockets.remove(h);
                    self.pending = None;
                }
                Err(e.into())
            }
        }
    }
}
impl<D: AsyncDevice> Drop for TcpListener<'_, D> {
    fn drop(&mut self) {
        if let Some(h) = self.pending {
            self.stack.sockets.remove(h);
        }
    }
}

/// A connected TCP socket. Drop initiates final close. Continue driving the
/// stack for FIN and TIME_WAIT processing. Use [Self::shutdown] to wait for
/// the peer's FIN acknowledgement while retaining the read half.
pub struct TcpStream<'a, D: AsyncDevice> {
    slot: Slot<'a, D>,
}
impl<D: AsyncDevice> TcpStream<'_, D> {
    fn socket(&self) -> &tcp::Socket {
        self.slot.stack.sockets.get(self.slot.h)
    }
    pub fn local_addr(&self) -> SocketAddr {
        self.socket()
            .local_endpoint()
            .expect("connected local address")
    }
    pub fn peer_addr(&self) -> SocketAddr {
        self.socket()
            .remote_endpoint()
            .expect("connected peer address")
    }
    pub fn metrics(&self) -> tcp::TransportMetrics {
        self.socket().transport_metrics()
    }
    pub async fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        let deadline = self.slot.stack.deadline();
        self.slot
            .stack
            .driver()
            .read(self.slot.h, buf, deadline)
            .await
    }
    pub async fn write(&mut self, buf: &[u8]) -> Result<usize> {
        let deadline = self.slot.stack.deadline();
        self.slot
            .stack
            .driver()
            .write(self.slot.h, buf, deadline)
            .await
    }
    /// Enqueue every byte under one deadline. Cancellation may leave a prefix
    /// queued. Use [Self::write] to track progress across cancellation points.
    pub async fn write_all(&mut self, buf: &[u8]) -> core::result::Result<(), WriteError> {
        let deadline = self.slot.stack.deadline();
        let mut written = 0;
        let mut driver = self.slot.stack.driver();
        while written < buf.len() {
            let n = driver
                .write(self.slot.h, &buf[written..], deadline)
                .await
                .map_err(|error| WriteError { written, error })?;
            if n == 0 {
                return Err(WriteError {
                    written,
                    error: Error::Closed,
                });
            }
            written += n;
        }
        Ok(())
    }
    /// Wait for cumulative TCP acknowledgement of all queued bytes.
    pub async fn drain(&mut self) -> Result<()> {
        let deadline = self.slot.stack.deadline();
        self.slot
            .stack
            .driver()
            .drain_tcp(self.slot.h, deadline)
            .await
    }
    /// Initiate half-close. Timing out does not undo the FIN.
    pub async fn shutdown(&mut self) -> Result<()> {
        let h = self.slot.h;
        self.slot.stack.sockets.get_mut::<tcp::Socket>(h).close();
        let deadline = self.slot.stack.deadline();
        self.slot
            .stack
            .driver()
            .until(deadline, |_, _, s| {
                let t = s.get::<tcp::Socket>(h);
                if let Some(e) = t.failure() {
                    return Poll::Ready(Err(Error::Connection(e)));
                }
                if matches!(
                    t.state(),
                    tcp::State::FinWait2 | tcp::State::TimeWait | tcp::State::Closed
                ) {
                    Poll::Ready(Ok(()))
                } else {
                    Poll::Pending
                }
            })
            .await
    }
}

/// An exclusively borrowed UDP endpoint. Drop removes the socket and any
/// queued datagrams. A successful send means local admission only.
pub struct UdpSocket<'a, D: AsyncDevice> {
    slot: Slot<'a, D>,
}
impl<D: AsyncDevice> UdpSocket<'_, D> {
    pub async fn send_to(&mut self, buf: &[u8], peer: SocketAddr) -> Result<()> {
        let deadline = self.slot.stack.deadline();
        self.slot
            .stack
            .driver()
            .send_to(self.slot.h, buf, peer, deadline)
            .await
    }
    pub async fn recv_from(&mut self) -> Result<(Vec<u8>, udp::UdpMetadata)> {
        let deadline = self.slot.stack.deadline();
        self.slot
            .stack
            .driver()
            .recv_from(self.slot.h, deadline)
            .await
    }
}
