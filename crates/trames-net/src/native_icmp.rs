// SPDX-License-Identifier: GPL-3.0-or-later
//! Guest raw echo ABI over host unprivileged ICMP datagrams. No host raw socket.
use super::*;
use core::mem::{size_of, size_of_val, zeroed};
use nix::libc;
use trames_platform::fd::AsRawFd;

pub(super) fn configure(socket: &RawNativeSocket, family: u32) -> Result<()> {
    let option = if family == 2 {
        libc::IP_RECVTTL
    } else {
        libc::IPV6_RECVHOPLIMIT
    };
    let level = if family == 2 {
        libc::IPPROTO_IP
    } else {
        libc::IPPROTO_IPV6
    };
    let enabled: libc::c_int = 1;
    // SAFETY: a live owned socket and an initialized integer of the native ABI.
    let result = unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            level,
            option,
            (&enabled as *const libc::c_int).cast(),
            size_of::<libc::c_int>() as _,
        )
    };
    if result != 0 {
        return Err(from_io(io::Error::last_os_error()));
    }
    #[cfg(any(target_os = "linux", target_os = "android"))]
    if family == 2 {
        let result = unsafe {
            libc::setsockopt(
                socket.as_raw_fd(),
                libc::IPPROTO_IP,
                libc::IP_PKTINFO,
                (&enabled as *const libc::c_int).cast(),
                size_of::<libc::c_int>() as _,
            )
        };
        if result != 0 {
            return Err(from_io(io::Error::last_os_error()));
        }
    }
    Ok(())
}
impl Endpoint {
    pub(super) fn receive_echo(&self, _family: u32, peek: bool) -> Result<egress::EchoFrame> {
        let mut data = vec![0u8; 65536];
        // SAFETY: sockaddr_storage/msghdr are C POD structures; all pointers below
        // refer to initialized, writable host-owned buffers for this call only.
        let mut source: libc::sockaddr_storage = unsafe { zeroed() };
        let mut control = [0usize; 64];
        let mut iov = libc::iovec {
            iov_base: data.as_mut_ptr().cast(),
            iov_len: data.len(),
        };
        let mut msg: libc::msghdr = unsafe { zeroed() };
        msg.msg_name = (&mut source as *mut libc::sockaddr_storage).cast();
        msg.msg_namelen = size_of::<libc::sockaddr_storage>() as _;
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = control.as_mut_ptr().cast();
        msg.msg_controllen = size_of_val(&control) as _;
        let length = unsafe {
            libc::recvmsg(
                self.as_fd().as_raw_fd(),
                &mut msg,
                if peek { libc::MSG_PEEK } else { 0 },
            )
        };
        if length < 0 {
            return Err(from_io(io::Error::last_os_error()));
        }
        data.truncate(length as usize);
        let address = unsafe {
            match source.ss_family as i32 {
                libc::AF_INET if msg.msg_namelen as usize >= size_of::<libc::sockaddr_in>() => {
                    let a =
                        &*(&source as *const libc::sockaddr_storage).cast::<libc::sockaddr_in>();
                    SocketAddr::new(Ipv4Addr::from(a.sin_addr.s_addr.to_ne_bytes()).into(), 0)
                }
                libc::AF_INET6 if msg.msg_namelen as usize >= size_of::<libc::sockaddr_in6>() => {
                    let a =
                        &*(&source as *const libc::sockaddr_storage).cast::<libc::sockaddr_in6>();
                    SocketAddr::new(Ipv6Addr::from(a.sin6_addr.s6_addr).into(), 0)
                }
                _ => return Err(NetError(5)),
            }
        };
        let mut hop = None;
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let mut destination = Ipv4Addr::UNSPECIFIED;
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        let destination = Ipv4Addr::UNSPECIFIED;
        // Kernel-produced ancillary records are bounded again before decoding.
        // CMSG_* performs the platform's alignment (Darwin differs from Linux).
        unsafe {
            let mut c = libc::CMSG_FIRSTHDR(&msg);
            let end = control.as_ptr() as usize
                + (msg.msg_controllen as usize).min(size_of_val(&control));
            while !c.is_null() && (c as usize) + size_of::<libc::cmsghdr>() <= end {
                let header = &*c;
                let bytes = libc::CMSG_DATA(c);
                if (header.cmsg_len as usize) < libc::CMSG_LEN(0) as usize
                    || c as usize + header.cmsg_len as usize > end
                {
                    break;
                }
                let size = header.cmsg_len as usize - libc::CMSG_LEN(0) as usize;
                if header.cmsg_level == libc::IPPROTO_IP
                    && matches!(header.cmsg_type, libc::IP_TTL | libc::IP_RECVTTL)
                    || header.cmsg_level == libc::IPPROTO_IPV6
                        && header.cmsg_type == libc::IPV6_HOPLIMIT
                {
                    hop = if size >= size_of::<libc::c_int>() {
                        u8::try_from(bytes.cast::<libc::c_int>().read_unaligned()).ok()
                    } else if size == 1 {
                        Some(*bytes)
                    } else {
                        None
                    };
                }
                #[cfg(any(target_os = "linux", target_os = "android"))]
                if header.cmsg_level == libc::IPPROTO_IP
                    && header.cmsg_type == libc::IP_PKTINFO
                    && size >= size_of::<libc::in_pktinfo>()
                {
                    destination = Ipv4Addr::from(
                        bytes
                            .cast::<libc::in_pktinfo>()
                            .read_unaligned()
                            .ipi_addr
                            .s_addr
                            .to_ne_bytes(),
                    );
                }
                c = libc::CMSG_NXTHDR(&msg, c);
            }
        }
        Ok(egress::EchoFrame {
            data,
            address,
            hop,
            destination,
        })
    }
    pub(super) fn discard_echo(&self) {
        // A rejected peek must not strand the first reply on this endpoint.
        let mut byte = 0u8;
        // SAFETY: one writable byte retained for this nonblocking call only.
        unsafe {
            libc::recv(
                self.as_fd().as_raw_fd(),
                (&mut byte as *mut u8).cast(),
                1,
                0,
            );
        }
    }
}
