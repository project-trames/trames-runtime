// SPDX-License-Identifier: GPL-3.0-or-later
//! Typed Win32/Winsock host calls. Guest flags/errno remain explicit in the
//! existing network layer; native SOCKET/HANDLE values never become Unix ints.
use super::NetError;
use core::time::Duration;
use trames_platform::fd::{AsRawFd, BorrowedFd};
use trames_shared::io;
use trames_shared::prelude::*;
use windows_sys::Win32::Networking::WinSock as wsa;
fn socket_error() -> io::Error {
    io::Error::from_raw_os_error(unsafe { wsa::WSAGetLastError() })
}
pub(super) fn only_v6(fd: BorrowedFd<'_>) -> io::Result<i32> {
    let mut bytes = [0u8; 4];
    let mut length = bytes.len() as i32;
    if unsafe {
        wsa::getsockopt(
            fd.as_raw_fd().socket()?,
            wsa::IPPROTO_IPV6,
            wsa::IPV6_V6ONLY,
            bytes.as_mut_ptr(),
            &mut length,
        )
    } != 0
    {
        return Err(socket_error());
    }
    // Some native providers return a single BOOLEAN rather than a DWORD. All
    // bytes are initialized; accept either reported width without uninit reads.
    if !matches!(length, 1 | 4) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(i32::from(bytes.iter().any(|byte| *byte != 0)))
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct HostErrno(pub i32);
impl HostErrno {
    pub const EINTR: Self = Self(wsa::WSAEINTR);
}
bitflags::bitflags! {
    #[derive(Clone, Copy, Default)]
    pub(super) struct PollFlags: i16 {
        const POLLIN=trames_platform::POLLIN;
        const POLLPRI=trames_platform::POLLPRI;
        const POLLOUT=trames_platform::POLLOUT;
        const POLLERR=trames_platform::POLLERR;
        const POLLHUP=trames_platform::POLLHUP;
        const POLLNVAL=trames_platform::POLLNVAL;
    }
}
pub(super) struct PollFd<'a> {
    fd: BorrowedFd<'a>,
    events: PollFlags,
    returned: PollFlags,
}
impl<'a> PollFd<'a> {
    pub fn new(fd: BorrowedFd<'a>, events: PollFlags) -> Self {
        Self {
            fd,
            events,
            returned: PollFlags::empty(),
        }
    }
    pub fn revents(&self) -> Option<PollFlags> {
        let mut ready = self.returned;
        // Winsock can report just POLLHUP for a peer FIN. In CLOSE_WAIT
        // the read side has EOF and the local write half remains open.
        // Keep real hangups and connection errors intact. Both single and
        // batched samples use this adapter, without probing ordinary IO.
        if ready.contains(PollFlags::POLLHUP)
            && !ready.intersects(PollFlags::POLLERR | PollFlags::POLLNVAL)
            && native_tcp_info(self.fd).is_ok_and(|info| info.State == wsa::TCPSTATE_CLOSE_WAIT)
        {
            ready.remove(PollFlags::POLLHUP);
            ready |= self.events & PollFlags::POLLIN;
        }
        Some(ready)
    }
}
#[derive(Clone, Copy)]
pub(super) struct PollTimeout(i32);
impl PollTimeout {
    pub const ZERO: Self = Self(0);
}
impl From<u16> for PollTimeout {
    fn from(value: u16) -> Self {
        Self(i32::from(value))
    }
}
impl TryFrom<Duration> for PollTimeout {
    type Error = core::num::TryFromIntError;
    fn try_from(value: Duration) -> Result<Self, Self::Error> {
        Ok(Self(
            value
                .as_millis()
                .saturating_add(u128::from(value.subsec_nanos() % 1_000_000 != 0))
                .try_into()?,
        ))
    }
}
pub(super) fn poll(fds: &mut [PollFd<'_>], timeout: PollTimeout) -> Result<i32, HostErrno> {
    let mut native: Vec<_> = fds
        .iter()
        .map(|fd| trames_platform::pollfd {
            fd: fd.fd.as_raw_fd(),
            events: fd.events.bits(),
            revents: 0,
        })
        .collect();
    // SAFETY: initialized bounded array; each PollFd retains its original borrow.
    let result = unsafe { trames_platform::poll(native.as_mut_ptr(), native.len(), timeout.0) };
    if result < 0 {
        return Err(HostErrno(
            io::Error::last_os_error().raw_os_error().unwrap_or(87),
        ));
    }
    for (fd, native) in fds.iter_mut().zip(native) {
        fd.returned = PollFlags::from_bits_truncate(native.revents);
    }
    Ok(result)
}
pub(super) fn from_io(error: io::Error) -> NetError {
    // WSA numbers are host codes. Only Linux errno values cross the guest ABI.
    let code = match error.raw_os_error() {
        Some(wsa::WSAEINTR) => 4,
        Some(wsa::WSAEBADF) => 9,
        Some(wsa::WSAEACCES) => 13,
        Some(wsa::WSAEFAULT) => 14,
        Some(wsa::WSAEINVAL) => 22,
        Some(wsa::WSAEMFILE) => 24,
        Some(wsa::WSAEWOULDBLOCK) => 11,
        Some(wsa::WSAEINPROGRESS) => 115,
        Some(wsa::WSAEALREADY) => 114,
        Some(wsa::WSAENOTSOCK) => 88,
        Some(wsa::WSAEDESTADDRREQ) => 89,
        Some(wsa::WSAEMSGSIZE) => 90,
        Some(wsa::WSAEPROTOTYPE) => 91,
        Some(wsa::WSAENOPROTOOPT) => 92,
        Some(wsa::WSAEPROTONOSUPPORT) => 93,
        Some(wsa::WSAESOCKTNOSUPPORT) => 94,
        Some(wsa::WSAEOPNOTSUPP) => 95,
        Some(wsa::WSAEPFNOSUPPORT) => 96,
        Some(wsa::WSAEAFNOSUPPORT) => 97,
        Some(wsa::WSAEADDRINUSE) => 98,
        Some(wsa::WSAEADDRNOTAVAIL) => 99,
        Some(wsa::WSAENETDOWN) => 100,
        Some(wsa::WSAENETUNREACH) => 101,
        Some(wsa::WSAENETRESET) => 102,
        Some(wsa::WSAECONNABORTED) => 103,
        Some(wsa::WSAECONNRESET) => 104,
        Some(wsa::WSAENOBUFS) => 105,
        Some(wsa::WSAEISCONN) => 106,
        Some(wsa::WSAENOTCONN) => 107,
        Some(wsa::WSAESHUTDOWN) => 108,
        Some(wsa::WSAETOOMANYREFS) => 109,
        Some(wsa::WSAETIMEDOUT) => 110,
        Some(wsa::WSAECONNREFUSED) => 111,
        Some(wsa::WSAEHOSTDOWN) => 112,
        Some(wsa::WSAEHOSTUNREACH) => 113,
        Some(wsa::WSA_OPERATION_ABORTED | wsa::WSAECANCELLED) => 125,
        _ => match error.kind() {
            io::ErrorKind::NotFound => 2,
            io::ErrorKind::PermissionDenied => 13,
            io::ErrorKind::Interrupted => 4,
            io::ErrorKind::WouldBlock => 11,
            io::ErrorKind::InvalidInput | io::ErrorKind::InvalidData => 22,
            io::ErrorKind::OutOfMemory => 12,
            io::ErrorKind::Unsupported => 95,
            io::ErrorKind::TimedOut => 110,
            io::ErrorKind::BrokenPipe => 32,
            io::ErrorKind::ConnectionRefused => 111,
            io::ErrorKind::ConnectionReset => 104,
            io::ErrorKind::ConnectionAborted => 103,
            io::ErrorKind::NotConnected => 107,
            io::ErrorKind::AddrInUse => 98,
            io::ErrorKind::AddrNotAvailable => 99,
            io::ErrorKind::NetworkDown => 100,
            io::ErrorKind::NetworkUnreachable => 101,
            io::ErrorKind::HostUnreachable => 113,
            _ => 5,
        },
    };
    NetError(code)
}
pub(super) fn keepalive_parameter(fd: BorrowedFd<'_>, name: u32) -> io::Result<i32> {
    let option = if name == 4 {
        wsa::TCP_KEEPIDLE
    } else {
        wsa::TCP_KEEPINTVL
    };
    let mut value: i32 = 0;
    let mut length = size_of_val(&value) as i32;
    // SAFETY: owned original socket and exact initialized native integer buffer.
    if unsafe {
        wsa::getsockopt(
            fd.as_raw_fd().socket()?,
            wsa::IPPROTO_TCP,
            option,
            (&raw mut value).cast(),
            &mut length,
        )
    } != 0
    {
        return Err(socket_error());
    }
    if length != size_of_val(&value) as i32 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(value)
}
fn native_tcp_info(fd: BorrowedFd<'_>) -> io::Result<wsa::TCP_INFO_v0> {
    let version: u32 = 0;
    let mut info = wsa::TCP_INFO_v0::default();
    let mut length = 0;
    // SAFETY: fixed native version and exact owned output storage. Synchronous
    // ioctl retains neither the borrow nor the local buffers after returning.
    if unsafe {
        wsa::WSAIoctl(
            fd.as_raw_fd().socket()?,
            wsa::SIO_TCP_INFO,
            (&raw const version).cast(),
            size_of_val(&version) as u32,
            (&raw mut info).cast(),
            size_of_val(&info) as u32,
            &mut length,
            core::ptr::null_mut(),
            None,
        )
    } != 0
    {
        return Err(socket_error());
    }
    if length != size_of_val(&info) as u32 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(info)
}
pub(super) fn tcp_read_closed(fd: BorrowedFd<'_>) -> io::Result<bool> {
    Ok(matches!(
        native_tcp_info(fd)?.State,
        wsa::TCPSTATE_CLOSED
            | wsa::TCPSTATE_CLOSE_WAIT
            | wsa::TCPSTATE_CLOSING
            | wsa::TCPSTATE_LAST_ACK
            | wsa::TCPSTATE_TIME_WAIT
    ))
}
pub(super) fn tcp_info(fd: BorrowedFd<'_>) -> io::Result<[u8; 104]> {
    let info = native_tcp_info(fd)?;
    let mut out = [0; 104];
    out[0] = match info.State {
        wsa::TCPSTATE_ESTABLISHED => 1,
        wsa::TCPSTATE_SYN_SENT => 2,
        wsa::TCPSTATE_SYN_RCVD => 3,
        wsa::TCPSTATE_FIN_WAIT_1 => 4,
        wsa::TCPSTATE_FIN_WAIT_2 => 5,
        wsa::TCPSTATE_TIME_WAIT => 6,
        wsa::TCPSTATE_CLOSED => 7,
        wsa::TCPSTATE_CLOSE_WAIT => 8,
        wsa::TCPSTATE_LAST_ACK => 9,
        wsa::TCPSTATE_LISTEN => 10,
        wsa::TCPSTATE_CLOSING => 11,
        _ => return Err(io::ErrorKind::InvalidData.into()),
    };
    out[5] = u8::from(info.TimestampsEnabled);
    let mss = info.Mss.max(1);
    for (offset, value) in [
        (16, info.Mss),
        (24, info.BytesInFlight.div_ceil(mss)),
        (68, info.RttUs),
        (80, info.Cwnd / mss),
        (96, info.RcvWnd),
    ] {
        out[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    Ok(out)
}
/// Native SDK vocabulary and a few existing host-call adapters. These are Rust
/// functions taking typed resources, not a POSIX ABI or an integer FD registry.
#[allow(non_camel_case_types)]
pub(super) mod libc {
    use super::wsa;
    pub use core::ffi::c_int;
    use trames_platform::fd::RawFd;
    pub type socklen_t = i32;
    pub use wsa::{FIONREAD, IPPROTO_IPV6, IPV6_TCLASS, MSG_OOB, MSG_PEEK};
    fn socket(fd: RawFd) -> Option<usize> {
        match fd.socket() {
            Ok(socket) => Some(socket),
            Err(_) => {
                unsafe {
                    windows_sys::Win32::Foundation::SetLastError(wsa::WSAENOTSOCK as u32);
                }
                None
            }
        }
    }
    fn result(code: i32) -> i32 {
        if code < 0 {
            unsafe {
                windows_sys::Win32::Foundation::SetLastError(wsa::WSAGetLastError() as u32);
            }
        }
        code
    }
    pub unsafe fn ioctl(fd: RawFd, command: i32, value: *mut i32) -> i32 {
        let Some(socket) = socket(fd) else {
            return -1;
        };
        result(unsafe { wsa::ioctlsocket(socket, command, value.cast()) })
    }
    pub unsafe fn getsockopt(
        fd: RawFd,
        level: i32,
        option: i32,
        value: *mut core::ffi::c_void,
        length: *mut socklen_t,
    ) -> i32 {
        let Some(socket) = socket(fd) else {
            return -1;
        };
        result(unsafe { wsa::getsockopt(socket, level, option, value.cast(), length) })
    }
    pub unsafe fn setsockopt(
        fd: RawFd,
        level: i32,
        option: i32,
        value: *const core::ffi::c_void,
        length: socklen_t,
    ) -> i32 {
        let Some(socket) = socket(fd) else {
            return -1;
        };
        result(unsafe { wsa::setsockopt(socket, level, option, value.cast(), length) })
    }
    pub unsafe fn recv(
        fd: RawFd,
        bytes: *mut core::ffi::c_void,
        length: usize,
        flags: i32,
    ) -> isize {
        let Some(socket) = socket(fd) else {
            return -1;
        };
        let Ok(length) = i32::try_from(length) else {
            unsafe {
                windows_sys::Win32::Foundation::SetLastError(wsa::WSAEMSGSIZE as u32);
            }
            return -1;
        };
        result(unsafe { wsa::recv(socket, bytes.cast(), length, flags) }) as isize
    }
}
#[cfg(test)]
mod tests {
    use super::super::*;
    use trames_shared::io::Write;
    fn until<T>(socket: &Arc<Socket>, mut operation: impl FnMut() -> Result<T>) -> T {
        let end = Instant::now() + Duration::from_secs(2);
        loop {
            match operation() {
                Ok(value) => return value,
                Err(NetError(11)) => assert!(Instant::now() < end),
                Err(error) => panic!("{error}"),
            }
            wait_with_fds(&[(socket.clone(), 1 | 4)], &[], Duration::from_millis(2)).unwrap();
        }
    }
    #[test]
    fn queued_udp_size_queries_keep_the_first_and_empty_datagrams_on_the_original_socket() {
        for ip in [
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V6(Ipv6Addr::LOCALHOST),
        ] {
            let network = Network::new(NetworkMode::Loopback);
            let socket = network
                .socket(if ip.is_ipv4() { 2 } else { 10 }, 2, 0)
                .unwrap();
            socket.bind(SocketAddr::new(ip, 0)).unwrap();
            let peer = UdpSocket::bind((ip, 0)).unwrap();
            for data in [b"one".as_slice(), b"second", b""] {
                peer.send_to(data, socket.local_addr().unwrap()).unwrap();
            }
            let end = Instant::now() + Duration::from_secs(2);
            loop {
                let mut queued = 0;
                assert_eq!(
                    unsafe {
                        libc::ioctl(
                            socket.native.as_fd().as_raw_fd(),
                            libc::FIONREAD,
                            &mut queued,
                        )
                    },
                    0
                );
                if queued == 9 {
                    break;
                }
                assert!(Instant::now() < end);
                std::thread::sleep(Duration::from_millis(1));
            }
            assert_eq!(socket.datagram_readable_bytes(), Ok(3));
            assert_eq!(socket.datagram_readable_bytes(), Ok(3));
            assert_eq!(socket.recv(64, 0).unwrap().data, b"one");
            assert_eq!(socket.datagram_readable_bytes(), Ok(6));
            assert_eq!(socket.recv(64, 0).unwrap().data, b"second");
            assert_eq!(socket.datagram_readable_bytes(), Ok(0));
            assert_eq!(socket.poll(1).unwrap(), 1);
            assert_eq!(socket.recv(64, 0).unwrap().length, 0);
            assert_eq!(socket.poll(1).unwrap(), 0);
        }
    }
    #[test]
    fn dual_stack_ipv4_packet_info_can_reply_from_the_same_original_destination() {
        let network = Network::new(NetworkMode::Full);
        let socket = network.socket(10, 2, 0).unwrap();
        socket.set_option(41, 26, 1).unwrap();
        socket.set_option(41, 49, 1).unwrap();
        socket.set_option(41, 26, 0).unwrap();
        socket.bind("[::]:0".parse().unwrap()).unwrap();
        let peer = UdpSocket::bind("127.0.0.1:0").unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        peer.send_to(
            b"mapped",
            SocketAddr::new(
                Ipv4Addr::LOCALHOST.into(),
                socket.local_addr().unwrap().port(),
            ),
        )
        .unwrap();
        let received = until(&socket, || socket.recv(64, 0));
        let info = received.packet_info.unwrap();
        assert_eq!(
            unmapped(SocketAddr::new(info.address, 0)).ip(),
            IpAddr::V4(Ipv4Addr::LOCALHOST)
        );
        socket
            .send_packet(&received.data, 0, received.address, info)
            .unwrap();
        let mut bytes = [0; 64];
        let (length, source) = peer.recv_from(&mut bytes).unwrap();
        assert_eq!(&bytes[..length], b"mapped");
        assert_eq!(source.ip(), IpAddr::V4(Ipv4Addr::LOCALHOST));
    }
    #[test]
    fn tcp_half_close_and_native_info_include_fin_behind_unread_original_bytes() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let network = Network::new(NetworkMode::Loopback);
        let socket = network.socket(2, 1, 0).unwrap();
        assert!(matches!(
            socket.connect(listener.local_addr().unwrap()),
            Ok(()) | Err(NetError(115))
        ));
        let (mut peer, _) = listener.accept().unwrap();
        until(&socket, || {
            if socket.connect_complete()? {
                Ok(())
            } else {
                Err(NetError(11))
            }
        });
        peer.write_all(b"before-fin").unwrap();
        peer.shutdown(Shutdown::Write).unwrap();
        until(&socket, || {
            if socket.poll(0x2001)? & 0x2000 != 0 {
                Ok(())
            } else {
                Err(NetError(11))
            }
        });
        assert_eq!(socket.tcp_info().unwrap()[0], 8);
        assert_eq!(socket.recv(64, MSG_PEEK).unwrap().data, b"before-fin");
        assert_eq!(socket.recv(64, 0).unwrap().data, b"before-fin");
        assert!(socket.recv(64, 0).unwrap().data.is_empty());
    }
}
