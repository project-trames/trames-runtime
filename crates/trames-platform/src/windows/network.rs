// SPDX-License-Identifier: GPL-3.0-or-later
//! Copied read-only host interface metadata. No host name, MAC, adapter handle
//! or configuration authority reaches a guest network namespace.
use std::{
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
};
use windows_sys::Win32::{
    Foundation::{ERROR_BUFFER_OVERFLOW, ERROR_NO_DATA, ERROR_SUCCESS},
    NetworkManagement::{
        IpHelper::{
            GetAdaptersAddresses, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER,
            GAA_FLAG_SKIP_FRIENDLY_NAME, GAA_FLAG_SKIP_MULTICAST, IF_TYPE_SOFTWARE_LOOPBACK,
            IP_ADAPTER_ADDRESSES_LH,
        },
        Ndis::IfOperStatusUp,
    },
    Networking::WinSock::{AF_INET, AF_INET6, AF_UNSPEC, SOCKADDR_IN, SOCKADDR_IN6},
};
#[derive(Debug)]
pub struct HostInterface {
    pub addresses: Vec<(IpAddr, u8)>,
    pub mtu: u32,
}
/// Select an active ordinary interface, preferring a usable IPv4 address and
/// then the host's interface metric. All returned bytes are independently owned.
pub fn primary_interface() -> io::Result<Option<HostInterface>> {
    let mut required = 15 * 1024u32;
    // The interface list may grow between calls. Retry the SDK's exact required
    // size; this is cold snapshot acquisition, never a periodic readiness loop.
    for _ in 0..3 {
        // u64 storage preserves the SDK list's alignment, unlike Vec<u8> casts.
        let words = (required as usize).div_ceil(size_of::<u64>());
        let mut storage = Vec::new();
        storage
            .try_reserve_exact(words)
            .map_err(|_| io::ErrorKind::OutOfMemory)?;
        storage.resize(words, 0u64);
        let head = storage.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
        let code = unsafe {
            GetAdaptersAddresses(
                AF_UNSPEC as u32,
                GAA_FLAG_SKIP_ANYCAST
                    | GAA_FLAG_SKIP_MULTICAST
                    | GAA_FLAG_SKIP_DNS_SERVER
                    | GAA_FLAG_SKIP_FRIENDLY_NAME,
                std::ptr::null(),
                head,
                &mut required,
            )
        };
        if code == ERROR_BUFFER_OVERFLOW {
            continue;
        }
        if code == ERROR_NO_DATA {
            return Ok(None);
        }
        if code != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(code as i32));
        }
        let mut cursor = head;
        let mut best: Option<((bool, u32), HostInterface)> = None;
        while !cursor.is_null() {
            // SAFETY: the successful OS snapshot owns the complete linked list
            // inside this aligned initialized allocation until storage drops.
            let adapter = unsafe { &*cursor };
            cursor = adapter.Next;
            if adapter.OperStatus != IfOperStatusUp || adapter.IfType == IF_TYPE_SOFTWARE_LOOPBACK {
                continue;
            }
            let mut current = adapter.FirstUnicastAddress;
            let mut addresses: Vec<(IpAddr, u8)> = Vec::new();
            while !current.is_null() {
                let unicast = unsafe { &*current };
                current = unicast.Next;
                let address = unicast.Address.lpSockaddr;
                if address.is_null() {
                    continue;
                }
                let prefix = unicast.OnLinkPrefixLength;
                let family = unsafe { (*address).sa_family };
                if family == AF_INET
                    && prefix <= 32
                    && unicast.Address.iSockaddrLength >= size_of::<SOCKADDR_IN>() as i32
                {
                    let address = unsafe { &*address.cast::<SOCKADDR_IN>() };
                    let ip = Ipv4Addr::from(unsafe { address.sin_addr.S_un.S_addr }.to_ne_bytes());
                    if !ip.is_unspecified() && !ip.is_loopback() {
                        addresses.push((ip.into(), prefix));
                    }
                } else if family == AF_INET6
                    && prefix <= 128
                    && unicast.Address.iSockaddrLength >= size_of::<SOCKADDR_IN6>() as i32
                {
                    let address = unsafe { &*address.cast::<SOCKADDR_IN6>() };
                    let ip = Ipv6Addr::from(unsafe { address.sin6_addr.u.Byte });
                    // The existing guest socket ABI does not forward host scope IDs.
                    if !ip.is_unspecified() && !ip.is_loopback() && !ip.is_unicast_link_local() {
                        addresses.push((ip.into(), prefix));
                    }
                }
            }
            if addresses.is_empty() {
                continue;
            }
            let no_ipv4 = !addresses.iter().any(|(ip, _)| ip.is_ipv4());
            let rank = (
                no_ipv4,
                if no_ipv4 {
                    adapter.Ipv6Metric
                } else {
                    adapter.Ipv4Metric
                },
            );
            if best.as_ref().is_none_or(|(old, _)| rank < *old) {
                best = Some((
                    rank,
                    HostInterface {
                        addresses,
                        mtu: adapter.Mtu,
                    },
                ));
            }
        }
        return Ok(best.map(|(_, interface)| interface));
    }
    Err(io::Error::from_raw_os_error(ERROR_BUFFER_OVERFLOW as i32))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn copied_addresses_bind_on_the_original_host_interface() {
        let Some(interface) = primary_interface().unwrap() else {
            return;
        };
        assert!(interface.mtu > 0);
        for (address, prefix) in interface.addresses {
            assert!(prefix <= if address.is_ipv4() { 32 } else { 128 });
            let socket = std::net::UdpSocket::bind((address, 0)).unwrap();
            assert_eq!(socket.local_addr().unwrap().ip(), address);
        }
    }
}
