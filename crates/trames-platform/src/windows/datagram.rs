// SPDX-License-Identifier: GPL-3.0-or-later
//! Native message I/O on one original datagram endpoint. Provider-specific
//! extension pointers are acquired once, alongside that endpoint's owned socket.
use super::fd::{AsFd, AsRawFd};
use std::{
    ffi::c_void,
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::Arc,
};
use windows_sys::{
    core::GUID,
    Win32::{Networking::WinSock::*, System::IO::OVERLAPPED},
};
type ReceiveMessage = unsafe extern "system" fn(
    usize,
    *mut WSAMSG,
    *mut u32,
    *mut OVERLAPPED,
    LPWSAOVERLAPPED_COMPLETION_ROUTINE,
) -> i32;
type SendMessage = unsafe extern "system" fn(
    usize,
    *const WSAMSG,
    u32,
    *mut u32,
    *mut OVERLAPPED,
    LPWSAOVERLAPPED_COMPLETION_ROUTINE,
) -> i32;
pub struct DatagramIo {
    socket: Arc<dyn AsFd + Send + Sync>,
    receive: ReceiveMessage,
    send: SendMessage,
}
pub struct DatagramMetadata {
    pub destination: Option<IpAddr>,
    pub ecn: Option<u8>,
}
impl DatagramIo {
    /// Retain a native duplicate. Use `from_shared` when socket options may
    /// change later, so native I/O keeps the exact original per-handle state.
    pub fn new(socket: impl AsFd) -> io::Result<Self> {
        Self::from_shared(Arc::new(socket.as_fd().try_clone_to_owned()?))
    }
    /// Retain the original handle itself, including live per-handle provider
    /// options. Runtime endpoints use this path instead of WSADuplicateSocket.
    pub fn from_shared<T: AsFd + Send + Sync + 'static>(socket: Arc<T>) -> io::Result<Self> {
        let native = socket.as_fd().as_raw_fd().socket()?;
        let mut receive: LPFN_WSARECVMSG = None;
        let mut send: LPFN_WSASENDMSG = None;
        // SAFETY: fixed SDK GUIDs select these exact function-pointer types;
        // this original endpoint owns the corresponding provider throughout use.
        unsafe {
            extension(
                native,
                &WSAID_WSARECVMSG,
                (&raw mut receive).cast(),
                size_of_val(&receive),
            )?;
            extension(
                native,
                &WSAID_WSASENDMSG,
                (&raw mut send).cast(),
                size_of_val(&send),
            )?;
        }
        Ok(Self {
            socket,
            receive: receive.ok_or(io::ErrorKind::Unsupported)?,
            send: send.ok_or(io::ErrorKind::Unsupported)?,
        })
    }
    pub fn enable_packet_info(&self, ipv6: bool, enabled: bool) -> io::Result<()> {
        let value = i32::from(enabled);
        let (level, option) = if ipv6 {
            (IPPROTO_IPV6, IPV6_PKTINFO)
        } else {
            (IPPROTO_IP, IP_PKTINFO)
        };
        if unsafe {
            setsockopt(
                self.socket.as_fd().as_raw_fd().socket()?,
                level,
                option,
                (&raw const value).cast(),
                size_of_val(&value) as i32,
            )
        } != 0
        {
            return Err(super::fd::socket_error());
        }
        if ipv6 && !self.boolean_option(IPPROTO_IPV6, IPV6_V6ONLY)? {
            // An AF_INET6 dual-stack socket receives IPv4 ancillary metadata at
            // IPPROTO_IP. Enabling IPV6_PKTINFO alone omits those packets' info.
            if unsafe {
                setsockopt(
                    self.socket.as_fd().as_raw_fd().socket()?,
                    IPPROTO_IP,
                    IP_PKTINFO,
                    (&raw const value).cast(),
                    size_of_val(&value) as i32,
                )
            } != 0
            {
                return Err(super::fd::socket_error());
            }
        }
        Ok(())
    }
    pub fn refresh_packet_info(&self) -> io::Result<()> {
        if !self.boolean_option(IPPROTO_IPV6, IPV6_V6ONLY)? {
            let enabled = self.boolean_option(IPPROTO_IPV6, IPV6_PKTINFO)?;
            self.enable_packet_info(false, enabled)?;
        }
        Ok(())
    }
    fn boolean_option(&self, level: i32, option: i32) -> io::Result<bool> {
        let mut value = [0u8; 4];
        let mut length = value.len() as i32;
        if unsafe {
            getsockopt(
                self.socket.as_fd().as_raw_fd().socket()?,
                level,
                option,
                value.as_mut_ptr(),
                &mut length,
            )
        } != 0
        {
            return Err(super::fd::socket_error());
        }
        if !matches!(length, 1 | 4) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(value.iter().any(|byte| *byte != 0))
    }
    /// The existing network layer supplies a full 64 KiB datagram scratch
    /// buffer, then applies guest MSG_TRUNC/count semantics to this same packet.
    pub fn receive(
        &self,
        data: &mut [u8],
        peek: bool,
    ) -> io::Result<(usize, SocketAddr, Option<IpAddr>)> {
        self.receive_message(data, peek)
            .map(|(length, peer, metadata)| (length, peer, metadata.destination))
    }
    pub fn receive_message(
        &self,
        data: &mut [u8],
        peek: bool,
    ) -> io::Result<(usize, SocketAddr, DatagramMetadata)> {
        let mut controls = [0usize; 64];
        let mut buffer = WSABUF {
            len: data
                .len()
                .try_into()
                .map_err(|_| io::ErrorKind::InvalidInput)?,
            buf: data.as_mut_ptr(),
        };
        let mut count = 0;
        let ((control_length, _flags), peer) = unsafe {
            socket2::SockAddr::try_init(|name, length| {
                let mut message = WSAMSG {
                    name: name.cast(),
                    namelen: *length,
                    lpBuffers: &mut buffer,
                    dwBufferCount: 1,
                    Control: WSABUF {
                        buf: controls.as_mut_ptr().cast(),
                        len: size_of_val(&controls) as u32,
                    },
                    dwFlags: if peek { MSG_PEEK as u32 } else { 0 },
                };
                if (self.receive)(
                    self.socket.as_fd().as_raw_fd().socket()?,
                    &mut message,
                    &mut count,
                    std::ptr::null_mut(),
                    None,
                ) != 0
                {
                    return Err(super::fd::socket_error());
                }
                if message.namelen < 0 || message.namelen > *length {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                *length = message.namelen;
                Ok((message.Control.len as usize, message.dwFlags))
            })?
        };
        let peer = peer.as_socket().ok_or(io::ErrorKind::InvalidData)?;
        let total = control_length.min(size_of_val(&controls));
        let mut offset = 0;
        let mut destination = None;
        let mut ecn = None;
        while offset + size_of::<CMSGHDR>() <= total {
            // SAFETY: header/data are copied only from the bounded original
            // aligned control buffer. No OS/guest supplied pointer is followed.
            let header = unsafe {
                controls
                    .as_ptr()
                    .cast::<u8>()
                    .add(offset)
                    .cast::<CMSGHDR>()
                    .read_unaligned()
            };
            let Some(end) = offset
                .checked_add(header.cmsg_len)
                .filter(|end| *end <= total)
            else {
                break;
            };
            if header.cmsg_len < header_length() {
                break;
            }
            let payload = offset + header_length();
            if header.cmsg_level == IPPROTO_IP
                && header.cmsg_type == IP_PKTINFO
                && end - payload >= size_of::<IN_PKTINFO>()
            {
                let info = unsafe {
                    controls
                        .as_ptr()
                        .cast::<u8>()
                        .add(payload)
                        .cast::<IN_PKTINFO>()
                        .read_unaligned()
                };
                destination =
                    Some(Ipv4Addr::from(unsafe { info.ipi_addr.S_un.S_addr }.to_ne_bytes()).into());
            } else if header.cmsg_level == IPPROTO_IPV6
                && header.cmsg_type == IPV6_PKTINFO
                && end - payload >= size_of::<IN6_PKTINFO>()
            {
                let info = unsafe {
                    controls
                        .as_ptr()
                        .cast::<u8>()
                        .add(payload)
                        .cast::<IN6_PKTINFO>()
                        .read_unaligned()
                };
                destination = Some(Ipv6Addr::from(unsafe { info.ipi6_addr.u.Byte }).into());
            }
            if ((header.cmsg_level == IPPROTO_IP && header.cmsg_type == IP_ECN)
                || (header.cmsg_level == IPPROTO_IPV6 && header.cmsg_type == IPV6_ECN))
                && end - payload >= size_of::<u32>()
            {
                let value = unsafe {
                    controls
                        .as_ptr()
                        .cast::<u8>()
                        .add(payload)
                        .cast::<u32>()
                        .read_unaligned()
                };
                if value <= 3 {
                    ecn = Some(value as u8);
                }
            }
            let Some(next) = aligned(header.cmsg_len)
                .and_then(|length| offset.checked_add(length))
                .filter(|next| *next > offset)
            else {
                break;
            };
            offset = next;
        }
        Ok((count as usize, peer, DatagramMetadata { destination, ecn }))
    }
    pub fn send(&self, data: &[u8], peer: SocketAddr, source: IpAddr) -> io::Result<usize> {
        self.send_with_options(data, peer, Some(source), None)
    }
    /// WinSock sends UDP ECN through IP_ECN/IPV6_ECN ancillary data. Keep the
    /// selected native source and ECN metadata on this exact original datagram.
    pub fn send_with_options(
        &self,
        data: &[u8],
        peer: SocketAddr,
        source: Option<IpAddr>,
        ecn: Option<u8>,
    ) -> io::Result<usize> {
        let source = source.map(wire_ip);
        if source.is_some_and(|source| wire_ip(peer.ip()).is_ipv4() != source.is_ipv4())
            || ecn.is_some_and(|ecn| ecn > 3)
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let address = socket2::SockAddr::from(peer);
        let mut controls = [0usize; 16];
        let mut control_length = 0;
        if let Some(source) = source {
            match source {
                IpAddr::V4(source) => push_control(
                    &mut controls,
                    &mut control_length,
                    IPPROTO_IP,
                    IP_PKTINFO,
                    IN_PKTINFO {
                        ipi_addr: IN_ADDR {
                            S_un: IN_ADDR_0 {
                                S_addr: u32::from_ne_bytes(source.octets()),
                            },
                        },
                        ipi_ifindex: 0,
                    },
                )?,
                IpAddr::V6(source) => push_control(
                    &mut controls,
                    &mut control_length,
                    IPPROTO_IPV6,
                    IPV6_PKTINFO,
                    IN6_PKTINFO {
                        ipi6_addr: IN6_ADDR {
                            u: IN6_ADDR_0 {
                                Byte: source.octets(),
                            },
                        },
                        ipi6_ifindex: 0,
                    },
                )?,
            }
        }
        if let Some(ecn) = ecn {
            let ipv4 = match peer.ip() {
                IpAddr::V4(_) => true,
                IpAddr::V6(ip) => ip.to_ipv4_mapped().is_some(),
            };
            push_control(
                &mut controls,
                &mut control_length,
                if ipv4 { IPPROTO_IP } else { IPPROTO_IPV6 },
                if ipv4 { IP_ECN } else { IPV6_ECN },
                u32::from(ecn),
            )?;
        }
        let mut buffer = WSABUF {
            buf: data.as_ptr().cast_mut(),
            len: data
                .len()
                .try_into()
                .map_err(|_| io::ErrorKind::InvalidInput)?,
        };
        let message = WSAMSG {
            name: address.as_ptr().cast_mut().cast(),
            namelen: address.len(),
            lpBuffers: &mut buffer,
            dwBufferCount: 1,
            Control: WSABUF {
                buf: controls.as_mut_ptr().cast(),
                len: control_length as u32,
            },
            dwFlags: 0,
        };
        let mut sent = 0;
        // SAFETY: all buffers are original bounded host-owned storage, retained
        // through this nonblocking synchronous call; no overlapped I/O escapes.
        if unsafe {
            (self.send)(
                self.socket.as_fd().as_raw_fd().socket()?,
                &message,
                0,
                &mut sent,
                std::ptr::null_mut(),
                None,
            )
        } != 0
        {
            return Err(super::fd::socket_error());
        }
        Ok(sent as usize)
    }
}
fn push_control<T: Copy>(
    controls: &mut [usize],
    length: &mut usize,
    level: i32,
    kind: i32,
    value: T,
) -> io::Result<()> {
    let size = header_length() + size_of::<T>();
    let end = length
        .checked_add(aligned(size).ok_or(io::ErrorKind::InvalidInput)?)
        .filter(|end| *end <= size_of_val(controls))
        .ok_or(io::ErrorKind::InvalidInput)?;
    // SAFETY: initialized aligned original storage contains this complete checked
    // header and native SDK payload; no external pointers are followed.
    unsafe {
        let start = controls.as_mut_ptr().cast::<u8>().add(*length);
        start.cast::<CMSGHDR>().write(CMSGHDR {
            cmsg_level: level,
            cmsg_type: kind,
            cmsg_len: size,
        });
        start
            .add(header_length())
            .cast::<T>()
            .write_unaligned(value);
    }
    *length = end;
    Ok(())
}

fn header_length() -> usize {
    size_of::<CMSGHDR>().next_multiple_of(align_of::<usize>())
}
fn wire_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(ip) => ip.to_ipv4_mapped().map_or(IpAddr::V6(ip), IpAddr::V4),
        ip => ip,
    }
}
fn aligned(length: usize) -> Option<usize> {
    length
        .checked_add(align_of::<usize>() - 1)
        .map(|length| length & !(align_of::<usize>() - 1))
}
unsafe fn extension(
    socket: usize,
    id: &GUID,
    function: *mut c_void,
    length: usize,
) -> io::Result<()> {
    let mut count = 0;
    if unsafe {
        WSAIoctl(
            socket,
            SIO_GET_EXTENSION_FUNCTION_POINTER,
            (id as *const GUID).cast(),
            size_of::<GUID>() as u32,
            function,
            length as u32,
            &mut count,
            std::ptr::null_mut(),
            None,
        )
    } != 0
    {
        return Err(super::fd::socket_error());
    }
    if count as usize != length {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    fn exchange(ip: IpAddr) {
        let socket = std::net::UdpSocket::bind((ip, 0)).unwrap();
        socket.set_nonblocking(true).unwrap();
        let io = DatagramIo::new(&socket).unwrap();
        io.enable_packet_info(ip.is_ipv6(), true).unwrap();
        let mut events = super::super::socket_events::SocketEvents::new(&socket).unwrap();
        let ready = events.duplicate().unwrap();
        let mut wait = crate::pollfd {
            fd: ready.as_raw_fd(),
            events: crate::POLLIN,
            revents: 0,
        };
        let _ = events.sample().unwrap();
        let peer = std::net::UdpSocket::bind((ip, 0)).unwrap();
        peer.set_read_timeout(Some(std::time::Duration::from_secs(2)))
            .unwrap();
        for bytes in [b"first".as_slice(), b"second"] {
            peer.send_to(bytes, socket.local_addr().unwrap()).unwrap();
            assert_eq!(unsafe { crate::poll(&mut wait, 1, 2000) }, 1);
            events.sample().unwrap();
            let mut buffer = [0; 65536];
            let (length, source, destination) = io.receive(&mut buffer, false).unwrap();
            assert_eq!(&buffer[..length], bytes);
            assert_eq!(source, peer.local_addr().unwrap());
            assert_eq!(destination, Some(ip));
            io.send(bytes, source, ip).unwrap();
            let (length, source) = peer.recv_from(&mut buffer).unwrap();
            assert_eq!(&buffer[..length], bytes);
            assert_eq!(source, socket.local_addr().unwrap());
        }
    }
    #[test]
    fn ipv4_packet_info_and_selected_source_remain_with_the_original_datagram() {
        exchange(Ipv4Addr::LOCALHOST.into());
    }
    #[test]
    fn ipv6_packet_info_rearms_the_original_observer_after_receive_message() {
        exchange(Ipv6Addr::LOCALHOST.into());
    }
    fn ecn_exchange(ip: IpAddr) {
        let receiver = std::net::UdpSocket::bind((ip, 0)).unwrap();
        let receive = DatagramIo::new(&receiver).unwrap();
        let enabled: i32 = 1;
        let (level, option) = if ip.is_ipv4() {
            (IPPROTO_IP, IP_RECVECN)
        } else {
            (IPPROTO_IPV6, IPV6_RECVECN)
        };
        assert_eq!(
            unsafe {
                setsockopt(
                    receiver.as_raw_fd().socket().unwrap(),
                    level,
                    option,
                    (&raw const enabled).cast(),
                    4,
                )
            },
            0
        );
        let sender = std::net::UdpSocket::bind((ip, 0)).unwrap();
        let send = DatagramIo::new(&sender).unwrap();
        for codepoint in [0, 1, 2] {
            send.send_with_options(
                b"ecn",
                receiver.local_addr().unwrap(),
                Some(ip),
                Some(codepoint),
            )
            .unwrap();
            let mut fd = crate::pollfd {
                fd: receiver.as_raw_fd(),
                events: crate::POLLIN,
                revents: 0,
            };
            assert_eq!(unsafe { crate::poll(&mut fd, 1, 2000) }, 1);
            let mut bytes = [0; 65536];
            let (length, peer, metadata) = receive.receive_message(&mut bytes, false).unwrap();
            assert_eq!(&bytes[..length], b"ecn");
            assert_eq!(peer, sender.local_addr().unwrap());
            assert_eq!(metadata.ecn, Some(codepoint));
        }
        // The Windows ECN API explicitly rejects applications sending CE.
        assert_eq!(
            send.send_with_options(b"ce", receiver.local_addr().unwrap(), Some(ip), Some(3))
                .unwrap_err()
                .raw_os_error(),
            Some(WSAEINVAL)
        );
    }
    #[test]
    fn ipv4_ecn_is_transmitted_with_the_selected_source_on_the_actual_packet() {
        ecn_exchange(Ipv4Addr::LOCALHOST.into());
    }
    #[test]
    fn ipv6_ecn_is_transmitted_with_the_selected_source_on_the_actual_packet() {
        ecn_exchange(Ipv6Addr::LOCALHOST.into());
    }
}
