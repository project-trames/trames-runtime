// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux host IPv4 UDP error queues, copied into the shared guest message model.
//! No guest pointer or ancillary layout is passed to the host kernel.
use super::*;
use core::mem;
use std::os::fd::RawFd;

pub(super) fn enable(fd: RawFd, enabled: bool) -> Result<()> {
    let value = i32::from(enabled);
    // SAFETY: owned live socket and one initialized native integer.
    if unsafe {
        libc::setsockopt(
            fd,
            libc::IPPROTO_IP,
            libc::IP_RECVERR,
            (&value as *const i32).cast(),
            mem::size_of_val(&value) as _,
        )
    } < 0
    {
        return Err(from_io(io::Error::last_os_error()));
    }
    Ok(())
}

pub(super) fn receive(fd: RawFd, count: usize, flags: u32, controls: u32) -> Result<Received> {
    if count > MAX_TRANSFER {
        return Err(NetError(22));
    }
    // Receive the complete original UDP payload so guest MSG_TRUNC and short
    // iovecs are serialized by the existing shared message-copy path.
    let mut data = vec![0u8; 65536];
    let mut ancillary = [0usize; 64];
    // SAFETY: POD objects, initialized and filled only through bounded host buffers.
    let mut address: libc::sockaddr_in = unsafe { mem::zeroed() };
    let mut msg: libc::msghdr = unsafe { mem::zeroed() };
    let mut iov = libc::iovec {
        iov_base: data.as_mut_ptr().cast(),
        iov_len: data.len(),
    };
    msg.msg_name = (&mut address as *mut libc::sockaddr_in).cast();
    msg.msg_namelen = mem::size_of_val(&address) as _;
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = ancillary.as_mut_ptr().cast();
    msg.msg_controllen = mem::size_of_val(&ancillary) as _;
    // MSG_ERRQUEUE never consumes ordinary UDP replies and is always nonblocking.
    let n = unsafe {
        libc::recvmsg(
            fd,
            &mut msg,
            libc::MSG_ERRQUEUE
                | libc::MSG_DONTWAIT
                | if flags & MSG_PEEK != 0 {
                    libc::MSG_PEEK
                } else {
                    0
                },
        )
    };
    if n < 0 {
        return Err(from_io(io::Error::last_os_error()));
    }
    if msg.msg_controllen as usize > mem::size_of_val(&ancillary)
        || msg.msg_flags & libc::MSG_CTRUNC != 0
    {
        return Err(NetError(5));
    }
    let peer = if address.sin_family as i32 == libc::AF_INET
        && msg.msg_namelen as usize >= mem::size_of_val(&address)
    {
        Some(SocketAddr::new(
            Ipv4Addr::from(address.sin_addr.s_addr.to_ne_bytes()).into(),
            u16::from_be(address.sin_port),
        ))
    } else {
        None
    };
    // SAFETY: the returned byte length was checked against initialized storage.
    let bytes = unsafe {
        core::slice::from_raw_parts(ancillary.as_ptr().cast::<u8>(), msg.msg_controllen as usize)
    };
    let header_len = unsafe { libc::CMSG_LEN(0) } as usize;
    let mut offset = 0;
    let mut error = None;
    let mut packet_info = None;
    let mut original_destination = None;
    while bytes.len().saturating_sub(offset) >= mem::size_of::<libc::cmsghdr>() {
        // SAFETY: complete native header within the bounded returned prefix.
        let header = unsafe {
            core::ptr::read_unaligned(bytes.as_ptr().add(offset).cast::<libc::cmsghdr>())
        };
        let cmsg_len = header.cmsg_len as usize;
        if cmsg_len < header_len || cmsg_len > bytes.len() - offset {
            return Err(NetError(5));
        }
        let payload = &bytes[offset + header_len..offset + cmsg_len];
        if header.cmsg_level == libc::IPPROTO_IP && header.cmsg_type == libc::IP_RECVERR {
            if payload.len() < 16 {
                return Err(NetError(5));
            }
            let reporter = if payload.len() >= 32
                && u16::from_ne_bytes(payload[16..18].try_into().unwrap()) as i32 == libc::AF_INET
            {
                Some(Ipv4Addr::from(<[u8; 4]>::try_from(&payload[20..24]).unwrap()).into())
            } else {
                None
            };
            error = Some(Box::new(crate::ExtendedError {
                errno: u32::from_ne_bytes(payload[0..4].try_into().unwrap()),
                origin: payload[4],
                kind: payload[5],
                code: payload[6],
                info: u32::from_ne_bytes(payload[8..12].try_into().unwrap()),
                reporter,
            }));
        }
        if controls & 1 != 0
            && header.cmsg_level == libc::IPPROTO_IP
            && header.cmsg_type == libc::IP_PKTINFO
            && payload.len() >= 12
        {
            let ip = Ipv4Addr::from(<[u8; 4]>::try_from(&payload[8..12]).unwrap());
            packet_info = Some(crate::PacketInfo {
                address: ip.into(),
                interface: if ip.is_loopback() { 1 } else { 2 },
            });
        }
        if controls & 2 != 0
            && header.cmsg_level == libc::IPPROTO_IP
            && header.cmsg_type == libc::IP_ORIGDSTADDR
            && payload.len() >= 16
            && u16::from_ne_bytes(payload[..2].try_into().unwrap()) as i32 == libc::AF_INET
        {
            original_destination = Some(SocketAddr::new(
                Ipv4Addr::from(<[u8; 4]>::try_from(&payload[4..8]).unwrap()).into(),
                u16::from_be_bytes(payload[2..4].try_into().unwrap()),
            ));
        }
        offset += cmsg_len.next_multiple_of(mem::size_of::<usize>());
    }
    if error.is_none() {
        return Err(NetError(5));
    }
    let length = n as usize;
    data.truncate(length.min(count));
    Ok(Received {
        stream_minimum: 0,
        netlink_address: None,
        packet_address: None,
        credentials: None,
        packet_info,
        ip: crate::ReceivedIp {
            error,
            original_destination,
            ..Default::default()
        },
        data,
        address: peer,
        length,
        truncated: length > count,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    fn wait_error(socket: &Arc<crate::Socket>, count: usize) -> Received {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match socket.recv(count, crate::MSG_ERRQUEUE) {
                Ok(record) => return record,
                Err(NetError(11)) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(2))
                }
                Err(error) => panic!("error queue did not complete: {error}"),
            }
        }
    }
    #[test]
    fn native_udp_error_queue_preserves_normal_data_and_reports_closed_port() {
        let server = UdpSocket::bind("127.0.0.1:0").unwrap();
        server
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let peer = server.local_addr().unwrap();
        let network = crate::Network::new(NetworkMode::Loopback);
        let socket = network.socket(2, 2, 0).unwrap();
        socket.set_option(0, 11, 1).unwrap();
        assert_eq!(socket.get_option(0, 11), Ok(1));
        socket.connect(peer).unwrap();
        assert_eq!(socket.send(b"request", 0, None), Ok(7));
        let mut data = [0u8; 32];
        let (length, client) = server.recv_from(&mut data).unwrap();
        assert_eq!(&data[..length], b"request");
        server.send_to(b"reply", client).unwrap();
        assert!(matches!(
            socket.recv(32, crate::MSG_ERRQUEUE),
            Err(NetError(11))
        ));
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match socket.recv(32, 0) {
                Ok(record) => {
                    assert_eq!(record.data, b"reply");
                    break;
                }
                Err(NetError(11)) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(2))
                }
                Err(error) => panic!("normal reply: {error}"),
            }
        }
        drop(server);
        socket.send(b"closed", 0, None).unwrap();
        let record = wait_error(&socket, 3);
        assert_eq!(record.data, b"clo");
        assert_eq!(record.length, 6);
        assert!(record.truncated);
        assert_eq!(record.address, Some(peer));
        let error = record.ip.error.unwrap();
        assert_eq!(
            (error.errno, error.origin, error.kind, error.code),
            (111, 2, 3, 3)
        );
        assert_eq!(error.reporter, Some(Ipv4Addr::LOCALHOST.into()));
        assert!(matches!(
            socket.recv(32, crate::MSG_ERRQUEUE),
            Err(NetError(11))
        ));
        socket.set_option(0, 11, 0).unwrap();
        assert_eq!(socket.get_option(0, 11), Ok(0));
    }
    #[test]
    fn native_udp_error_queue_accepts_option_after_connect_and_zero_capacity() {
        let server = UdpSocket::bind("127.0.0.1:0").unwrap();
        let peer = server.local_addr().unwrap();
        let network = crate::Network::new(NetworkMode::Loopback);
        let socket = network.socket(2, 2, 0).unwrap();
        socket.connect(peer).unwrap();
        socket.set_option(0, 11, 1).unwrap();
        drop(server);
        socket.send(b"zero", 0, None).unwrap();
        let record = wait_error(&socket, 0);
        assert!(record.data.is_empty() && record.truncated);
        assert_eq!(record.length, 4);
        assert_eq!(record.ip.error.unwrap().errno, 111);
    }
}
