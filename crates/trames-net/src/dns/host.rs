// SPDX-License-Identifier: GPL-3.0-or-later
//! System resolver calls stay on the original bounded worker pool. A wake
//! only announces queue work. Cancellation removes the owned request itself.
use super::*;
use core::net::IpAddr;
use std::sync::{mpsc, Mutex};

pub(super) struct Pool {
    signal: mpsc::SyncSender<()>,
}
impl Pool {
    pub(super) fn new(queue: Arc<Queue>) -> Self {
        let (signal, rx) = mpsc::sync_channel(2);
        let rx = Arc::new(Mutex::new(rx));
        for _ in 0..2 {
            let rx = rx.clone();
            let queue = queue.clone();
            let _ = std::thread::Builder::new()
                .name("trames-dns".into())
                .spawn(move || loop {
                    if rx.lock().unwrap().recv().is_err() {
                        break;
                    }
                    while let Some(request) = queue.pop() {
                        let q = request.question();
                        let answer = if matches!(q.kind, 1 | 28) {
                            resolve_addresses(q)
                        } else {
                            resolve_records(q)
                        };
                        request.complete(answer);
                    }
                });
        }
        Self { signal }
    }
    pub(super) fn wake(&self) -> bool {
        !matches!(
            self.signal.try_send(()),
            Err(mpsc::TrySendError::Disconnected(_))
        )
    }
}

#[cfg(unix)]
unsafe extern "C" {
    fn trames_dns_send(query: *const u8, query_len: i32, reply: *mut u8, reply_len: i32) -> i32;
}
#[cfg(unix)]
fn resolve_records(question: &Question) -> Response {
    let mut packet = vec![0; 65535];
    // SAFETY: C receives only bounded, owned wire buffers on this DNS worker.
    // It uses a per-call resolver context (or musl's stateless res_send), never
    // guest memory or a shared mutable resolver object.
    let size = unsafe {
        trames_dns_send(
            question.packet.as_ptr(),
            question.packet.len() as i32,
            packet.as_mut_ptr(),
            packet.len() as i32,
        )
    };
    if size < 12
        || size as usize > packet.len()
        || packet[..2] != question.packet[..2]
        || packet[2] & 0x80 == 0
    {
        return Response::Addresses(vec![], 2);
    }
    packet.truncate(size as usize);
    Response::Wire(packet)
}
// A name may have addresses in only one family. SERVFAIL makes musl
// retry both questions and can discard a successful answer for its peer.
#[cfg(unix)]
fn address_error(code: i32) -> u8 {
    use nix::libc;
    match code {
        #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
        libc::EAI_NODATA => 0,
        // EAI_ADDRFAMILY is not exported by the libc crate. These are
        // the host netdb.h values for a name without this address family.
        #[cfg(target_os = "linux")]
        -9 => 0,
        #[cfg(any(target_vendor = "apple", target_os = "android"))]
        1 => 0,
        libc::EAI_NONAME => 3,
        _ => 2,
    }
}

#[cfg(all(
    test,
    any(target_os = "linux", target_os = "android", target_vendor = "apple")
))]
#[test]
fn missing_address_family_is_nodata_not_a_resolver_failure() {
    use nix::libc;
    assert_eq!(address_error(libc::EAI_NODATA), 0);
    assert_eq!(address_error(libc::EAI_NONAME), 3);
    assert_eq!(address_error(libc::EAI_AGAIN), 2);
    assert_eq!(address_error(libc::EAI_FAIL), 2);
}

// Resolve only the requested family. An A query must not wait for an unrelated
// AAAA timeout in the host resolver (and vice versa). The blocking call remains
// on the two bounded workers; guest memory/pointers never enter this API.
#[cfg(unix)]
fn resolve(name: &str, kind: u16) -> (Vec<IpAddr>, u8) {
    use nix::libc;
    let Ok(name) = alloc::ffi::CString::new(name) else {
        return (vec![], 1);
    };
    // SAFETY: zero is a valid addrinfo hint, the CString is NUL terminated,
    // result is written by libc. Each owned result is freed exactly once.
    let mut hints: libc::addrinfo = unsafe { core::mem::zeroed() };
    hints.ai_family = if kind == 1 {
        libc::AF_INET
    } else {
        libc::AF_INET6
    };
    hints.ai_socktype = libc::SOCK_STREAM;
    let mut list = core::ptr::null_mut();
    let code = unsafe { libc::getaddrinfo(name.as_ptr(), core::ptr::null(), &hints, &mut list) };
    if code != 0 {
        return (vec![], address_error(code));
    }
    struct Addresses(*mut libc::addrinfo);
    impl Drop for Addresses {
        fn drop(&mut self) {
            unsafe { libc::freeaddrinfo(self.0) }
        }
    }
    let owned = Addresses(list);
    let mut out = vec![];
    let mut cursor = owned.0;
    while !cursor.is_null() {
        // SAFETY: nodes/address storage belong to the live libc result list.
        // Family and length are checked before copying either sockaddr type.
        let node = unsafe { &*cursor };
        if !node.ai_addr.is_null() {
            if node.ai_family == libc::AF_INET
                && (node.ai_addrlen as usize) >= core::mem::size_of::<libc::sockaddr_in>()
            {
                let a = unsafe { &*(node.ai_addr as *const libc::sockaddr_in) };
                out.push(core::net::Ipv4Addr::from(u32::from_be(a.sin_addr.s_addr)).into());
            } else if node.ai_family == libc::AF_INET6
                && (node.ai_addrlen as usize) >= core::mem::size_of::<libc::sockaddr_in6>()
            {
                let a = unsafe { &*(node.ai_addr as *const libc::sockaddr_in6) };
                out.push(core::net::Ipv6Addr::from(a.sin6_addr.s6_addr).into());
            }
        }
        cursor = node.ai_next;
    }
    (out, 0)
}
#[cfg(windows)]
fn resolve_records(question: &Question) -> Response {
    match trames_platform::dns::query_wire(
        &question.packet,
        core::time::Duration::from_secs(3),
        question.tcp,
    ) {
        Ok(packet)
            if packet.len() >= 12
                && packet[..2] == question.packet[..2]
                && packet[2] & 0x80 != 0 =>
        {
            Response::Wire(packet)
        }
        Err(error) if error.raw_os_error() == Some(9501) => {
            // DNS_INFO_NO_RECORDS is NODATA, not a nonexistent name.
            Response::Addresses(Vec::new(), 0)
        }
        Err(error) if error.raw_os_error() == Some(9003) => Response::Addresses(Vec::new(), 3),
        _ => Response::Addresses(Vec::new(), 2),
    }
}
#[cfg(windows)]
fn resolve_addresses(question: &Question) -> Response {
    match trames_platform::dns::resolve_host(&question.name, question.kind == 28) {
        Ok(addresses) => address_response(addresses, 0),
        Err(error) if error.raw_os_error() == Some(11004) => Response::Addresses(Vec::new(), 0),
        Err(error) if error.raw_os_error() == Some(11001) => {
            // WSAHOST_NOT_FOUND also means "no result for these parameters".
            // An A-only host can produce it for AF_INET6. Only the original
            // question's native DNS result can distinguish NODATA/NXDOMAIN;
            // never query the unrelated family or invent a negative name.
            resolve_records(question)
        }
        Err(_) => Response::Addresses(Vec::new(), 2),
    }
}
#[cfg(unix)]
fn resolve_addresses(question: &Question) -> Response {
    let (addresses, code) = resolve(&question.name, question.kind);
    address_response(addresses, code)
}
fn address_response(mut addresses: Vec<IpAddr>, code: u8) -> Response {
    addresses.sort();
    addresses.dedup();
    Response::Addresses(addresses, code)
}
