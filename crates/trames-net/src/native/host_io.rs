// SPDX-License-Identifier: GPL-3.0-or-later
//! Nonblocking transport operations. Only this adapter translates descriptor
//! errors, OS addresses and platform-specific readiness into kernel values.
use super::*;
use trames_shared::io::Read;

fn send_flags() -> i32 {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        nix::libc::MSG_NOSIGNAL
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
        0
    } // Apple socket is configured with SO_NOSIGPIPE at creation.
}
fn read_tcp(endpoint: &Endpoint, socket: &TcpStream, data: &mut [u8], flags: u32) -> Result<usize> {
    #[cfg(windows)]
    if endpoint.oob_inline()? {
        if flags & MSG_OOB != 0 {
            return Err(NetError(22));
        }
        if endpoint.native_urgent_pending()? {
            return Err(NetError(95));
        }
    }
    #[cfg(target_vendor = "apple")]
    {
        let cursor = if flags & MSG_OOB != 0 {
            Some(endpoint.urgent_cursor.get_or_init(Default::default))
        } else {
            endpoint.urgent_cursor.get()
        };
        if let Some(cursor) = cursor {
            return cursor.lock().unwrap().read(endpoint, socket, data, flags);
        }
    }
    #[cfg(not(target_vendor = "apple"))]
    let _ = endpoint;
    host_read(socket, data, flags)
}
pub(super) fn host_read(socket: &TcpStream, data: &mut [u8], flags: u32) -> Result<usize> {
    if flags & MSG_OOB != 0 {
        let native_flags = libc::MSG_OOB
            | if flags & MSG_PEEK != 0 {
                libc::MSG_PEEK
            } else {
                0
            };
        // SAFETY: recv only fills the supplied mutable slice and retains no pointer.
        let n = unsafe {
            libc::recv(
                socket.as_raw_fd(),
                data.as_mut_ptr().cast(),
                data.len(),
                native_flags,
            )
        };
        return if n < 0 {
            Err(from_io(trames_shared::io::Error::last_os_error()))
        } else {
            Ok(n as usize)
        };
    }
    if flags & MSG_PEEK != 0 {
        socket.peek(data)
    } else {
        let mut socket = socket;
        socket.read(data)
    }
    .map_err(from_io)
}

impl Endpoint {
    pub(super) fn error_queue(&self) -> bool {
        cfg!(target_os = "linux")
    }
    #[cfg(not(target_os = "linux"))]
    pub(super) fn enable_errors(&self, _: bool) -> Result<()> {
        Err(NetError(92))
    }
    #[cfg(not(target_os = "linux"))]
    pub(super) fn receive_error(&self, _: usize, _: u32, _: u32) -> Result<Received> {
        Err(NetError(95))
    }
    pub(super) fn dedicated_echo(&self) -> bool {
        #[cfg(windows)]
        return matches!(self.socket, NativeSocket::Echo(_));
        #[cfg(unix)]
        false
    }
    pub(super) fn bind(&self, address: SocketAddr) -> Result<()> {
        #[cfg(windows)]
        if let NativeSocket::Echo(echo) = &self.socket {
            return echo.bind(address);
        }
        self.control()?.bind(&address.into()).map_err(from_io)
    }
    pub(super) fn listen(&self, backlog: i32) -> Result<()> {
        self.control()?.listen(backlog).map_err(from_io)
    }
    pub(super) fn accept(&self, reservation: Reservation) -> Result<(Arc<Self>, SocketAddr)> {
        let (native, peer) = self.control()?.accept().map_err(from_io)?;
        configure(&native)?;
        let peer = peer.as_socket().ok_or(NetError(5))?;
        Ok((
            Self::new(native, 1, reservation, Connection::Connected),
            peer,
        ))
    }
    pub(super) fn connect(&self, address: SocketAddr) -> Result<()> {
        #[cfg(windows)]
        if let NativeSocket::Echo(echo) = &self.socket {
            echo.connect(address);
            return Ok(());
        }
        let result = self.control()?.connect(&address.into()).map_err(from_io);
        #[cfg(windows)]
        if matches!(self.socket, NativeSocket::Tcp(_)) && result == Err(NetError(11)) {
            return Err(NetError(115));
        }
        result
    }
    pub(super) fn take_error(&self) -> Result<Option<u32>> {
        #[cfg(windows)]
        if matches!(self.socket, NativeSocket::Echo(_)) {
            return Ok(None);
        }
        Ok(self
            .control()?
            .take_error()
            .map_err(from_io)?
            .map(|error| from_io(error).0))
    }
    pub(super) fn address_for(&self, _family: u32, _idle: bool) -> Result<SocketAddr> {
        #[cfg(windows)]
        if let NativeSocket::Echo(echo) = &self.socket {
            return Ok(echo.local_addr());
        }
        let address = self.control()?.local_addr();
        #[cfg(windows)]
        if address.as_ref().is_err_and(|error| {
            error.raw_os_error() == Some(windows_sys::Win32::Networking::WinSock::WSAEINVAL)
        }) && _idle
        {
            return Ok(SocketAddr::new(
                if _family == 2 {
                    Ipv4Addr::UNSPECIFIED.into()
                } else {
                    Ipv6Addr::UNSPECIFIED.into()
                },
                0,
            ));
        }
        address.map_err(from_io)?.as_socket().ok_or(NetError(5))
    }

    pub(super) fn peer_addr(&self) -> Result<SocketAddr> {
        #[cfg(windows)]
        if let NativeSocket::Echo(echo) = &self.socket {
            return echo.peer_addr();
        }
        self.control()?
            .peer_addr()
            .map_err(from_io)?
            .as_socket()
            .ok_or(NetError(5))
    }

    pub(super) fn shutdown(&self, how: u32) -> Result<()> {
        #[cfg(windows)]
        if let NativeSocket::Echo(echo) = &self.socket {
            return echo.shutdown(how);
        }
        let how = match how {
            0 => Shutdown::Read,
            1 => Shutdown::Write,
            2 => Shutdown::Both,
            _ => return Err(NetError(22)),
        };
        self.control()?.shutdown(how).map_err(from_io)
    }

    pub(super) fn datagram_readable_bytes(&self) -> Result<usize> {
        #[cfg(windows)]
        {
            // Winsock FIONREAD returns the total record queue. Query one whole
            // original datagram without consuming it, including an empty one.
            let NativeSocket::Udp(socket) = &self.socket else {
                return Err(NetError(25));
            };
            let mut bytes = vec![0; 65536];
            match socket.peek_from(&mut bytes) {
                Ok((length, _)) => Ok(length),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(0),
                Err(error) => Err(from_io(error)),
            }
        }
        #[cfg(unix)]
        {
            let fd = self.as_fd().as_raw_fd();
            let mut bytes: libc::c_int = 0;
            // Darwin FIONREAD includes the entire record queue and its overhead.
            // SO_NREAD returns the first datagram length. Linux FIONREAD does too.
            #[cfg(target_vendor = "apple")]
            let result = {
                let mut len = core::mem::size_of_val(&bytes) as libc::socklen_t;
                unsafe {
                    libc::getsockopt(
                        fd,
                        libc::SOL_SOCKET,
                        libc::SO_NREAD,
                        (&mut bytes as *mut libc::c_int).cast(),
                        &mut len,
                    )
                }
            };
            #[cfg(not(target_vendor = "apple"))]
            let result = unsafe { libc::ioctl(fd, libc::FIONREAD, &mut bytes) };
            if result == -1 {
                return Err(from_io(trames_shared::io::Error::last_os_error()));
            }
            Ok(bytes.max(0) as usize)
        }
    }
    pub(super) fn at_mark(&self) -> Result<bool> {
        #[cfg(target_vendor = "apple")]
        if let Some(cursor) = self.urgent_cursor.get() {
            if cursor.lock().unwrap().marked() && !self.native_urgent_pending()? {
                return Ok(true);
            }
        }
        self.host_at_mark()
    }
    pub(super) fn tcp_readable_bytes(&self) -> Result<usize> {
        #[cfg(windows)]
        if let NativeSocket::Echo(echo) = &self.socket {
            return Ok(echo.next_len());
        }
        let mut bytes: libc::c_int = 0;
        // The kernel writes one integer while this endpoint owns the host FD.
        if unsafe { libc::ioctl(self.as_fd().as_raw_fd(), libc::FIONREAD, &mut bytes) } == -1 {
            return Err(from_io(trames_shared::io::Error::last_os_error()));
        }
        Ok(bytes.max(0) as usize)
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    pub(super) fn send_tcp_more(&self, bytes: &[u8]) -> Result<usize> {
        self.control()?
            .send_with_flags(bytes, send_flags() | libc::MSG_MORE)
            .map_err(from_io)
    }

    pub(super) fn send_connected(&self, bytes: &[u8]) -> Result<usize> {
        #[cfg(windows)]
        let bytes = if bytes.len() > 4096 {
            let cap = self
                .send_buffer_size()
                .unwrap_or(64 * 1024)
                .clamp(4096, MAX_TRANSFER);
            &bytes[..bytes.len().min(cap)]
        } else {
            bytes
        };
        self.control()?
            .send_with_flags(bytes, send_flags())
            .map_err(from_io)
    }
    pub(super) fn send_packet(
        &self,
        bytes: &[u8],
        peer: SocketAddr,
        source: IpAddr,
    ) -> Result<usize> {
        pktinfo::send(self, bytes, peer, source)
    }
    pub(super) fn send(
        self: &Arc<Self>,
        bytes: &[u8],
        urgent: bool,
        address: Option<SocketAddr>,
    ) -> Result<usize> {
        #[cfg(windows)]
        if let NativeSocket::Echo(echo) = &self.socket {
            let peer = address
                .or_else(|| echo.peer_addr().ok())
                .ok_or(NetError(89))?;
            return echo.send(bytes, peer, self.clone());
        }
        #[cfg(windows)]
        if matches!(self.socket, NativeSocket::Udp(_)) {
            let values = self
                .udp_ecn
                .each_ref()
                .map(|ecn| ecn.load(core::sync::atomic::Ordering::Relaxed));
            if values != [0; 2] {
                let peer = address
                    .or_else(|| self.peer_addr().ok())
                    .ok_or(NetError(89))?;
                let ecn = values[usize::from(unmapped(peer).is_ipv6())];
                if ecn != 0 {
                    return self
                        .packet_io()?
                        .send_with_options(bytes, peer, None, Some(ecn))
                        .map_err(from_io);
                }
            }
        }
        if urgent {
            self.control()?
                .send_with_flags(bytes, libc::MSG_OOB | send_flags())
                .map_err(from_io)
        } else if let Some(address) = address {
            self.control()?
                .send_to_with_flags(bytes, &address.into(), send_flags())
                .map_err(from_io)
        } else {
            self.send_connected(bytes)
        }
    }
    pub(super) fn read_tcp(&self, data: &mut [u8], flags: u32) -> Result<usize> {
        let NativeSocket::Tcp(tcp) = &self.socket else {
            return Err(NetError(95));
        };
        read_tcp(self, tcp, data, flags)
    }
    pub(super) fn receive_datagram(
        &self,
        data: &mut [u8],
        peek: bool,
        controls: bool,
    ) -> Result<(usize, SocketAddr, Option<IpAddr>)> {
        let NativeSocket::Udp(socket) = &self.socket else {
            return Err(NetError(95));
        };
        if controls {
            return pktinfo::receive(self, data, peek);
        }
        let (length, peer) = if peek {
            socket.peek_from(data)
        } else {
            socket.recv_from(data)
        }
        .map_err(from_io)?;
        Ok((length, peer, None))
    }
    #[cfg(target_os = "linux")]
    pub(super) fn receive_error(
        &self,
        count: usize,
        flags: u32,
        controls: u32,
    ) -> Result<Received> {
        udp_errors::receive(self.as_fd().as_raw_fd(), count, flags, controls)
    }
    pub(super) fn sample(&self, events: u16, _connected: bool) -> Result<u16> {
        #[cfg(windows)]
        if let NativeSocket::Echo(echo) = &self.socket {
            return Ok(echo.poll(events));
        }
        let mut wanted = PollFlags::empty();
        if events & 0x2001 != 0 {
            wanted |= PollFlags::POLLIN;
        }
        if events & 2 != 0 {
            wanted |= PollFlags::POLLPRI;
        }
        if events & 4 != 0 {
            wanted |= PollFlags::POLLOUT;
        }
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let (ready, read_hangup) = {
            // nix's PollFlags omits POLLRDHUP and rejects unknown revents.
            // Keep the original native poll, preserving that Linux event bit.
            let mut fd = nix::libc::pollfd {
                fd: self.as_fd().as_raw_fd(),
                events: wanted.bits()
                    | if events & 0x2000 != 0 {
                        nix::libc::POLLRDHUP
                    } else {
                        0
                    },
                revents: 0,
            };
            // SAFETY: one initialized host pollfd, live owned FD, zero timeout.
            if unsafe { nix::libc::poll(&mut fd, 1, 0) } < 0 {
                return Err(from_io(io::Error::last_os_error()));
            }
            (
                PollFlags::from_bits_truncate(fd.revents),
                fd.revents & nix::libc::POLLRDHUP != 0,
            )
        };
        #[cfg(any(target_vendor = "apple", windows))]
        let fds = {
            let mut fds = [PollFd::new(self.as_fd(), wanted)];
            poll(&mut fds, PollTimeout::ZERO).map_err(from_errno)?;
            fds
        };
        #[cfg(windows)]
        let ready = fds[0].revents().unwrap_or(PollFlags::empty());
        #[cfg(target_vendor = "apple")]
        let (ready, read_hangup) = apple_ready(
            &fds[0],
            events & 0x2000 != 0 && _connected && matches!(self.socket, NativeSocket::Tcp(_)),
        );
        let mut result = 0;
        #[cfg(target_vendor = "apple")]
        if events & 2 != 0
            && matches!(self.socket, NativeSocket::Tcp(_))
            && (self.native_urgent_pending()?
                || self
                    .urgent_cursor
                    .get()
                    .is_some_and(|c| c.lock().unwrap().pending()))
        {
            result |= 2;
        }
        for (native, guest) in [
            (PollFlags::POLLIN, 1),
            (PollFlags::POLLPRI, 2),
            (PollFlags::POLLOUT, 4),
            (PollFlags::POLLERR, 8),
            (PollFlags::POLLHUP, 16),
            (PollFlags::POLLNVAL, 32),
        ] {
            if ready.contains(native) {
                result |= guest;
            }
        }
        #[cfg(unix)]
        if read_hangup {
            result |= 0x2000;
        }
        #[cfg(windows)]
        if events & 0x2000 != 0
            && ready.contains(PollFlags::POLLIN)
            && matches!(self.socket, NativeSocket::Tcp(_))
            && _connected
            && host_windows::tcp_read_closed(self.as_fd()).map_err(from_io)?
        {
            result |= 0x2000;
        }
        Ok(result & (events | 8 | 16 | 32))
    }
}

#[cfg(target_vendor = "apple")]
fn apple_ready(fd: &PollFd<'_>, watch_fin: bool) -> (PollFlags, bool) {
    const CLOSE_WAIT: u8 = 5;
    let mut ready = fd.revents().unwrap_or(PollFlags::empty());
    let hangup = ready.contains(PollFlags::POLLHUP)
        && !ready.intersects(PollFlags::POLLERR | PollFlags::POLLNVAL);
    // Darwin lacks POLLRDHUP. A peek misses FIN behind unread bytes.
    if !(hangup || watch_fin && ready.contains(PollFlags::POLLIN)) {
        return (ready, false);
    }
    let Ok(info) = host_options::tcp_connection_info(fd.as_fd()) else {
        return (ready, false);
    };
    if hangup && info.tcpi_state == CLOSE_WAIT {
        ready.remove(PollFlags::POLLHUP);
        ready |= fd.events() & PollFlags::POLLIN;
        // Combined read/write polls can hide write readiness after peer FIN.
        // Sample write alone so a full send buffer still applies backpressure.
        if fd.events().contains(PollFlags::POLLOUT) && !ready.contains(PollFlags::POLLOUT) {
            let mut write = [PollFd::new(fd.as_fd(), PollFlags::POLLOUT)];
            if poll(&mut write, PollTimeout::ZERO).is_ok() {
                ready |= write[0].revents().unwrap_or(PollFlags::empty());
            }
        }
    }
    (
        ready,
        watch_fin && matches!(info.tcpi_state, 0 | CLOSE_WAIT | 7 | 8 | 10),
    )
}

/// One level sample per fabric transaction, rather than one poll/recv per idle
/// gateway flow per packet round. Scheduler sleep/wakeup remains in HostEvents.
pub(crate) fn ready_many(sockets: &[(&Arc<Socket>, u16)]) -> Vec<u16> {
    sample_many(
        sockets
            .iter()
            .map(|(s, wanted)| (s.native.as_ref(), *wanted)),
    )
}
pub(super) fn sample_many<'a>(sockets: impl Iterator<Item = (&'a Endpoint, u16)>) -> Vec<u16> {
    let mut fds: Vec<_> = sockets
        .map(|(s, wanted)| {
            let mut flags = PollFlags::empty();
            if wanted & 1 != 0 {
                flags |= PollFlags::POLLIN;
            }
            if wanted & 4 != 0 {
                flags |= PollFlags::POLLOUT;
            }
            PollFd::new(s.as_fd(), flags)
        })
        .collect();
    if fds.is_empty() {
        return Vec::new();
    }
    if poll(&mut fds, PollTimeout::ZERO).is_err() {
        return vec![8; fds.len()];
    }
    fds.iter()
        .map(|fd| {
            #[cfg(target_vendor = "apple")]
            let flags = apple_ready(fd, false).0;
            #[cfg(not(target_vendor = "apple"))]
            let flags = fd.revents().unwrap_or(PollFlags::empty());
            [
                (PollFlags::POLLIN, 1),
                (PollFlags::POLLOUT, 4),
                (PollFlags::POLLERR, 8),
                (PollFlags::POLLHUP, 16),
                (PollFlags::POLLNVAL, 32),
            ]
            .into_iter()
            .filter(|(flag, _)| flags.contains(*flag))
            .fold(0, |out, (_, bit)| out | bit)
        })
        .collect()
}

#[cfg(unix)]
pub(super) fn from_io(error: io::Error) -> NetError {
    error
        .raw_os_error()
        .map_or(NetError(5), |e| from_errno(HostErrno::from_raw(e)))
}
#[cfg(unix)]
pub(super) fn from_errno(error: HostErrno) -> NetError {
    // Host errno numbers differ on Darwin. Only supported errors cross the ABI.
    use HostErrno::*;
    NetError(match error {
        EPERM => 1,
        EINTR => 4,
        EIO => 5,
        EBADF => 9,
        EAGAIN => 11,
        ENOMEM => 12,
        EACCES => 13,
        EFAULT => 14,
        EINVAL => 22,
        ENFILE => 23,
        EMFILE => 24,
        ENOSPC => 28,
        EPIPE => 32,
        EPROTO => 71,
        ENOTSOCK => 88,
        EDESTADDRREQ => 89,
        EMSGSIZE => 90,
        EPROTOTYPE => 91,
        ENOPROTOOPT => 92,
        EPROTONOSUPPORT => 93,
        ESOCKTNOSUPPORT => 94,
        EOPNOTSUPP => 95,
        #[cfg(target_vendor = "apple")]
        ENOTSUP => 95,
        EPFNOSUPPORT => 96,
        EAFNOSUPPORT => 97,
        EADDRINUSE => 98,
        EADDRNOTAVAIL => 99,
        ENETDOWN => 100,
        ENETUNREACH => 101,
        ENETRESET => 102,
        ECONNABORTED => 103,
        ECONNRESET => 104,
        ENOBUFS => 105,
        EISCONN => 106,
        ENOTCONN => 107,
        ESHUTDOWN => 108,
        ETOOMANYREFS => 109,
        ETIMEDOUT => 110,
        ECONNREFUSED => 111,
        EHOSTDOWN => 112,
        EHOSTUNREACH => 113,
        EALREADY => 114,
        EINPROGRESS => 115,
        ECANCELED => 125,
        _ => 5,
    })
}

#[cfg(windows)]
pub(super) fn from_io(error: io::Error) -> NetError {
    host_windows::from_io(error)
}
#[cfg(windows)]
pub(super) fn from_errno(error: HostErrno) -> NetError {
    from_io(io::Error::from_raw_os_error(error.0))
}
