// SPDX-License-Identifier: GPL-3.0-or-later
//! Actual host transport ownership, without namespace/path Arc projections.
use super::*;
use crate::socket_quota::Reservation;
use std::sync::Mutex;

pub(super) struct Endpoint {
    // Drop the observer before the watched descriptor, then return its quota.
    // This entire lifetime can end on the executing worker.
    events: Mutex<Option<edge::Events>>,
    #[cfg(windows)]
    packet_io: std::sync::OnceLock<trames_platform::DatagramIo>,
    #[cfg(target_vendor = "apple")]
    urgent: std::sync::OnceLock<trames_platform::fd::OwnedFd>,
    #[cfg(target_vendor = "apple")]
    pub(super) urgent_cursor: std::sync::OnceLock<Mutex<urgent::Cursor>>,
    #[cfg(windows)]
    pub(super) oob_inline: core::sync::atomic::AtomicBool,
    #[cfg(windows)]
    pub(super) udp_ecn: [core::sync::atomic::AtomicU8; 2],
    pub(super) socket: NativeSocket,
    pub(super) state: state::State,
    pub(super) completion: Mutex<()>,
    pub(super) receive_control_update: Mutex<()>,
    pub(super) keepalive: Mutex<()>,
    _reservation: Reservation,
}
impl Endpoint {
    pub(super) fn open(
        family: u32,
        request: crate::admission::Internet,
        reservation: Reservation,
    ) -> Result<Arc<Self>> {
        use crate::admission::Transport;
        let domain = if family == 2 {
            Domain::IPV4
        } else {
            Domain::IPV6
        };
        let (ty, native_protocol) = match request.transport {
            Transport::Tcp => (Type::STREAM, Protocol::TCP),
            Transport::Udp => (Type::DGRAM, Protocol::UDP),
            Transport::Ping | Transport::Raw => match request.protocol {
                1 => (Type::DGRAM, Protocol::ICMPV4),
                58 => (Type::DGRAM, Protocol::ICMPV6),
                _ => return Err(NetError(93)),
            },
        };
        let kind = request.transport.tag();
        #[cfg(windows)]
        if matches!(native_protocol, Protocol::ICMPV4 | Protocol::ICMPV6) {
            return Ok(Self::transport(
                NativeSocket::Echo(icmp::Transport::new(family)?),
                reservation,
                Connection::Idle,
            ));
        }
        let native = RawNativeSocket::new(domain, ty, Some(native_protocol)).map_err(from_io)?;
        configure(&native)?;
        #[cfg(unix)]
        if kind == 4 {
            icmp::configure(&native, family)?;
        }
        if family == 10 {
            // Linux TCP/UDP default to dual stack, including on Apple hosts
            // whose system default may differ. ICMP sockets stay v6-only.
            native
                .set_only_v6(native_protocol == Protocol::ICMPV6)
                .map_err(from_io)?;
        }
        Ok(Self::new(native, kind, reservation, Connection::Idle))
    }

    #[cfg(windows)]
    pub(super) fn set_only_v6(&self, enabled: bool) -> Result<()> {
        self.control()?.set_only_v6(enabled).map_err(from_io)?;
        if let Some(packet_io) = self.packet_io.get() {
            packet_io.refresh_packet_info().map_err(from_io)?;
        }
        Ok(())
    }
    pub(super) fn oob_inline(&self) -> Result<bool> {
        #[cfg(windows)]
        return Ok(self.oob_inline.load(core::sync::atomic::Ordering::Relaxed));
        #[cfg(unix)]
        self.control()?.out_of_band_inline().map_err(from_io)
    }
    #[cfg(windows)]
    pub(super) fn packet_io(&self) -> Result<&trames_platform::DatagramIo> {
        if self.packet_io.get().is_none() {
            // Resolve provider-specific native entry points once per original
            // endpoint. Failed initialization remains retryable; a racing
            // successful initializer only releases this call's duplicate.
            let NativeSocket::Udp(socket) = &self.socket else {
                return Err(NetError(95));
            };
            let io = trames_platform::DatagramIo::from_shared(socket.clone()).map_err(from_io)?;
            let _ = self.packet_io.set(io);
        }
        Ok(self.packet_io.get().unwrap())
    }
    #[cfg(target_vendor = "apple")]
    pub(super) fn urgent_fd(&self) -> io::Result<trames_platform::fd::BorrowedFd<'_>> {
        if let Some(fd) = self.urgent.get() {
            return Ok(fd.as_fd());
        }
        let fd = edge::urgent_queue(self.as_fd())?;
        Ok(self.urgent.get_or_init(|| fd).as_fd())
    }
    pub(super) fn poll_event_fd(&self) -> io::Result<trames_platform::fd::OwnedFd> {
        #[cfg(windows)]
        if let NativeSocket::Echo(echo) = &self.socket {
            return echo.as_fd().try_clone_to_owned();
        }
        let mut events = self.events.lock().unwrap();
        if events.is_none() {
            *events = Some(
                edge::Events::new(self.as_fd().as_raw_fd())
                    .ok_or_else(|| io::Error::other("native edge observer unavailable"))?,
            );
        }
        events.as_ref().unwrap().duplicate()
    }
    pub(super) fn host_at_mark(&self) -> Result<bool> {
        #[cfg(target_os = "android")]
        {
            let mut mark: libc::c_int = 0;
            // Bionic has no public sockatmark symbol; this is the same original
            // kernel query on our retained socket, with no extra socket state.
            let result = unsafe {
                libc::ioctl(
                    self.as_fd().as_raw_fd(),
                    0x8905, /* SIOCATMARK, Android NDK asm-generic/sockios.h */
                    &mut mark,
                )
            };
            if result < 0 {
                Err(from_io(io::Error::last_os_error()))
            } else {
                Ok(mark != 0)
            }
        }
        #[cfg(all(unix, not(target_os = "android")))]
        {
            unsafe extern "C" {
                fn sockatmark(fd: libc::c_int) -> libc::c_int;
            }
            // SAFETY: POSIX sockatmark queries our live socket.
            match unsafe { sockatmark(self.as_fd().as_raw_fd()) } {
                -1 => Err(from_io(io::Error::last_os_error())),
                n => Ok(n != 0),
            }
        }
        #[cfg(windows)]
        {
            if self.native_urgent_pending()? {
                // Winsock reports OOB presence, not the byte's position within
                // the stream. Never fabricate a Linux urgent mark from it.
                Err(NetError(95))
            } else {
                Ok(false)
            }
        }
    }
    #[cfg(windows)]
    pub(super) fn native_urgent_pending(&self) -> Result<bool> {
        let mut source = [PollFd::new(self.as_fd(), PollFlags::POLLPRI)];
        poll(&mut source, PollTimeout::ZERO).map_err(from_errno)?;
        Ok(source[0]
            .revents()
            .is_some_and(|ready| ready.contains(PollFlags::POLLPRI)))
    }
    pub(super) fn new(
        native: RawNativeSocket,
        kind: u32,
        reservation: Reservation,
        connection: Connection,
    ) -> Arc<Self> {
        Self::transport(
            if kind == 1 {
                NativeSocket::Tcp(native.into())
            } else {
                NativeSocket::udp(native)
            },
            reservation,
            connection,
        )
    }
    pub(super) fn transport(
        socket: NativeSocket,
        reservation: Reservation,
        connection: Connection,
    ) -> Arc<Self> {
        Arc::new(Self {
            events: Mutex::default(),
            #[cfg(windows)]
            packet_io: Default::default(),
            #[cfg(target_vendor = "apple")]
            urgent: Default::default(),
            #[cfg(target_vendor = "apple")]
            urgent_cursor: Default::default(),
            #[cfg(windows)]
            oob_inline: Default::default(),
            #[cfg(windows)]
            udp_ecn: Default::default(),
            state: state::State::new(connection),
            completion: Mutex::default(),
            receive_control_update: Mutex::default(),
            keepalive: Mutex::default(),
            socket,
            _reservation: reservation,
        })
    }
    pub(super) fn poll_epoch(&self) -> Option<[u64; 2]> {
        #[cfg(windows)]
        if let NativeSocket::Echo(echo) = &self.socket {
            return Some(echo.epoch());
        }
        let mut events = self.events.lock().unwrap();
        if events.is_none() {
            *events = Some(edge::Events::new(self.as_fd().as_raw_fd())?);
        }
        #[cfg(unix)]
        {
            Some(events.as_mut().unwrap().sample())
        }
        #[cfg(windows)]
        {
            events.as_mut().unwrap().sample().ok()
        }
    }
}
impl core::ops::Deref for Endpoint {
    type Target = NativeSocket;
    fn deref(&self) -> &Self::Target {
        &self.socket
    }
}

pub(super) fn configure(socket: &RawNativeSocket) -> Result<()> {
    socket.set_nonblocking(true).map_err(from_io)?;
    socket.set_recv_buffer_size(64 * 1024).map_err(from_io)?;
    socket.set_send_buffer_size(64 * 1024).map_err(from_io)?;
    // Never let a guest socket deliver SIGPIPE to the host application.
    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "tvos",
        target_os = "watchos",
        target_os = "visionos"
    ))]
    socket.set_nosigpipe(true).map_err(from_io)?;
    Ok(())
}

#[cfg(unix)]
type HostUdp = UdpSocket;
#[cfg(windows)]
type HostUdp = Arc<UdpSocket>;
pub(super) enum NativeSocket {
    Tcp(TcpStream),
    Udp(HostUdp),
    #[cfg(windows)]
    Echo(icmp::Transport),
}
impl NativeSocket {
    fn udp(native: RawNativeSocket) -> Self {
        let socket: UdpSocket = native.into();
        #[cfg(unix)]
        {
            Self::Udp(socket)
        }
        #[cfg(windows)]
        {
            Self::Udp(Arc::new(socket))
        }
    }
    pub(super) fn control(&self) -> Result<SockRef<'_>> {
        Ok(match self {
            Self::Tcp(socket) => SockRef::from(socket),
            #[cfg(unix)]
            Self::Udp(socket) => SockRef::from(socket),
            #[cfg(windows)]
            Self::Udp(socket) => SockRef::from(socket.as_ref()),
            #[cfg(windows)]
            Self::Echo(_) => return Err(NetError(95)),
        })
    }
}
impl AsFd for NativeSocket {
    fn as_fd(&self) -> BorrowedFd<'_> {
        match self {
            Self::Tcp(socket) => socket.as_fd(),
            Self::Udp(socket) => socket.as_fd(),
            #[cfg(windows)]
            Self::Echo(socket) => socket.as_fd(),
        }
    }
}
