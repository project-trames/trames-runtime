// SPDX-License-Identifier: GPL-3.0-or-later
//! Host-configured Windows name service. Callers use their existing bounded
//! DNS workers; no guest pointer or execution slot enters a blocking resolver.
use super::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::{
    ffi::c_void,
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    ptr::NonNull,
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};
use windows_sys::Win32::{
    Foundation::{DNS_REQUEST_PENDING, WAIT_OBJECT_0, WAIT_TIMEOUT},
    NetworkManagement::Dns::*,
    Networking::WinSock::{
        self, ADDRINFOW, AF_INET, AF_INET6, SOCKADDR_IN, SOCKADDR_IN6, SOCK_STREAM,
    },
    System::{
        LibraryLoader::{GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32},
        Threading::{CreateEventW, SetEvent, WaitForSingleObject, INFINITE},
    },
};
fn initialize_winsock() -> io::Result<()> {
    static INITIALIZED: OnceLock<Result<(), i32>> = OnceLock::new();
    INITIALIZED
        .get_or_init(|| {
            let mut data = WinSock::WSADATA::default();
            // This single process-lifetime reference, like std's Winsock setup,
            // remains valid for every live resolver/socket and needs no service.
            let code = unsafe { WinSock::WSAStartup(0x0202, &mut data) };
            if code == 0 {
                Ok(())
            } else {
                Err(code)
            }
        })
        .map_err(io::Error::from_raw_os_error)
}
/// Resolve only the requested address family through Windows namespace providers,
/// including the hosts file. The result owns copied addresses, never addrinfo.
pub fn resolve_host(name: &str, ipv6: bool) -> io::Result<Vec<IpAddr>> {
    initialize_winsock()?;
    if name.contains('\0') {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let name: Vec<_> = name.encode_utf16().chain(Some(0)).collect();
    let hints = ADDRINFOW {
        ai_family: if ipv6 {
            AF_INET6 as i32
        } else {
            AF_INET as i32
        },
        ai_socktype: SOCK_STREAM,
        ..Default::default()
    };
    let mut head = std::ptr::null_mut();
    let code = unsafe { WinSock::GetAddrInfoW(name.as_ptr(), std::ptr::null(), &hints, &mut head) };
    if code != 0 {
        return Err(io::Error::from_raw_os_error(code));
    }
    struct Addresses(*mut ADDRINFOW);
    impl Drop for Addresses {
        fn drop(&mut self) {
            unsafe {
                WinSock::FreeAddrInfoW(self.0);
            }
        }
    }
    let addresses = Addresses(head);
    let mut cursor = addresses.0;
    let mut out = Vec::new();
    for _ in 0..64 {
        let Some(node) = NonNull::new(cursor) else {
            break;
        };
        // SAFETY: the original successful result owns this finite linked list
        // and its sockaddr storage through Addresses Drop. Family/size select ABI.
        let node = unsafe { node.as_ref() };
        cursor = node.ai_next;
        if node.ai_addr.is_null() {
            continue;
        }
        if node.ai_family == AF_INET as i32 && node.ai_addrlen >= size_of::<SOCKADDR_IN>() {
            let address = unsafe { &*node.ai_addr.cast::<SOCKADDR_IN>() };
            out.push(Ipv4Addr::from(unsafe { address.sin_addr.S_un.S_addr }.to_ne_bytes()).into());
        } else if node.ai_family == AF_INET6 as i32 && node.ai_addrlen >= size_of::<SOCKADDR_IN6>()
        {
            let address = unsafe { &*node.ai_addr.cast::<SOCKADDR_IN6>() };
            out.push(Ipv6Addr::from(unsafe { address.sin6_addr.u.Byte }).into());
        }
    }
    Ok(out)
}

type QueryRaw =
    unsafe extern "system" fn(*const DNS_QUERY_RAW_REQUEST, *mut DNS_QUERY_RAW_CANCEL) -> i32;
type CancelRaw = unsafe extern "system" fn(*const DNS_QUERY_RAW_CANCEL) -> i32;
type FreeRaw = unsafe extern "system" fn(*const DNS_QUERY_RAW_RESULT);
struct Api {
    query: QueryRaw,
    cancel: CancelRaw,
    free: FreeRaw,
}
fn api() -> io::Result<&'static Api> {
    static API: OnceLock<Result<Api, i32>> = OnceLock::new();
    API.get_or_init(|| {
        let name: Vec<_> = "dnsapi.dll".encode_utf16().chain(Some(0)).collect();
        // Keep the system DLL loaded for the process lifetime, including every
        // late completion callback. Never search a guest/current directory.
        let module = unsafe {
            LoadLibraryExW(
                name.as_ptr(),
                std::ptr::null_mut(),
                LOAD_LIBRARY_SEARCH_SYSTEM32,
            )
        };
        if module.is_null() {
            return Err(io::Error::last_os_error().raw_os_error().unwrap_or(126));
        }
        let query = unsafe { GetProcAddress(module, c"DnsQueryRaw".as_ptr().cast()) }.ok_or(127)?;
        let cancel =
            unsafe { GetProcAddress(module, c"DnsCancelQueryRaw".as_ptr().cast()) }.ok_or(127)?;
        let free = unsafe { GetProcAddress(module, c"DnsQueryRawResultFree".as_ptr().cast()) }
            .ok_or(127)?;
        // SAFETY: fixed SDK export names/signatures from the retained system DLL.
        Ok(Api {
            query: unsafe {
                std::mem::transmute::<unsafe extern "system" fn() -> isize, QueryRaw>(query)
            },
            cancel: unsafe {
                std::mem::transmute::<unsafe extern "system" fn() -> isize, CancelRaw>(cancel)
            },
            free: unsafe {
                std::mem::transmute::<unsafe extern "system" fn() -> isize, FreeRaw>(free)
            },
        })
    })
    .as_ref()
    .map_err(|code| io::Error::from_raw_os_error(*code))
}
struct ResultOwner {
    pointer: NonNull<DNS_QUERY_RAW_RESULT>,
    free: FreeRaw,
}
// SAFETY: callback transfers exclusive ownership of an OS-allocated result;
// the original request's Mutex publishes it to exactly one receiving worker.
unsafe impl Send for ResultOwner {}
impl Drop for ResultOwner {
    fn drop(&mut self) {
        unsafe {
            (self.free)(self.pointer.as_ptr());
        }
    }
}
struct Pending {
    done: OwnedFd,
    result: Mutex<Option<ResultOwner>>,
    api: &'static Api,
}
unsafe extern "system" fn completed(context: *const c_void, result: *const DNS_QUERY_RAW_RESULT) {
    // SAFETY: one retained Arc was given to this one-shot native callback. An
    // immediate submission error reclaims it instead, per DnsQueryRaw contract.
    let pending = unsafe { Arc::from_raw(context.cast::<Pending>()) };
    *pending
        .result
        .lock()
        .unwrap_or_else(|error| error.into_inner()) =
        NonNull::new(result.cast_mut()).map(|pointer| ResultOwner {
            pointer,
            free: pending.api.free,
        });
    // The callback keeps the event alive even if its waiting caller has retired.
    unsafe {
        SetEvent(pending.done.as_raw_fd().handle().unwrap() as _);
    }
}
/// Preserve raw records, compression and negative replies while applying the
/// host's configured DNS servers, NRPT and encrypted-DNS policy.
pub fn query_wire(packet: &[u8], timeout: Duration, tcp: bool) -> io::Result<Vec<u8>> {
    query_with_servers(packet, timeout, tcp, &mut [], 0)
}
fn query_with_servers(
    packet: &[u8],
    timeout: Duration,
    tcp: bool,
    servers: &mut [DNS_CUSTOM_SERVER],
    options: u64,
) -> io::Result<Vec<u8>> {
    if !(12..=65535).contains(&packet.len()) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let server_count = servers
        .len()
        .try_into()
        .map_err(|_| io::ErrorKind::InvalidInput)?;
    // Match the original caller's transport. TCP framing keeps complete large
    // answers, while UDP retains its advertised DNS/EDNS payload semantics.
    let mut framed = Vec::with_capacity(packet.len() + 2);
    if tcp {
        framed.extend_from_slice(&(packet.len() as u16).to_be_bytes());
    }
    framed.extend_from_slice(packet);
    let api = api()?;
    let event = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
    if event.is_null() {
        return Err(io::Error::last_os_error());
    }
    let pending = Arc::new(Pending {
        done: unsafe { OwnedFd::from_raw_fd(RawFd::Event(event as isize)) },
        result: Mutex::new(None),
        api,
    });
    let callback_owner = Arc::into_raw(pending.clone());
    let request = DNS_QUERY_RAW_REQUEST {
        version: DNS_QUERY_RAW_REQUEST_VERSION1,
        resultsVersion: DNS_QUERY_RAW_RESULTS_VERSION1,
        dnsQueryRawSize: framed.len() as u32,
        // The SDK copies this owned input before DnsQueryRaw returns.
        dnsQueryRaw: framed.as_mut_ptr(),
        queryOptions: options | u64::from(DNS_QUERY_NO_MULTICAST),
        queryCompletionCallback: Some(completed),
        queryContext: callback_owner.cast_mut().cast(),
        protocol: if tcp {
            DNS_PROTOCOL_TCP
        } else {
            DNS_PROTOCOL_UDP
        },
        customServersSize: server_count,
        customServers: if servers.is_empty() {
            std::ptr::null_mut()
        } else {
            servers.as_mut_ptr()
        },
        ..Default::default()
    };
    let mut cancel = DNS_QUERY_RAW_CANCEL::default();
    let code = unsafe { (api.query)(&request, &mut cancel) };
    if code != DNS_REQUEST_PENDING {
        // SAFETY: submission failed; the documented contract schedules no callback.
        drop(unsafe { Arc::from_raw(callback_owner) });
        return Err(io::Error::from_raw_os_error(code));
    }
    let milliseconds = timeout
        .as_millis()
        .saturating_add(u128::from(timeout.subsec_nanos() % 1_000_000 != 0))
        .min(u128::from(INFINITE - 1)) as u32;
    let status = unsafe { WaitForSingleObject(event, milliseconds) };
    if status != WAIT_OBJECT_0 {
        let error = if status == WAIT_TIMEOUT {
            io::ErrorKind::TimedOut.into()
        } else {
            io::Error::last_os_error()
        };
        unsafe {
            (api.cancel)(&cancel);
        }
        // Cancellation still completes asynchronously. The callback's Arc owns
        // its event and result, so returning cannot release a live callback context.
        return Err(error);
    }
    let result = pending
        .result
        .lock()
        .unwrap()
        .take()
        .ok_or_else(|| io::Error::other("DNS completion returned no result"))?;
    // SAFETY: the callback transferred this SDK result and all response storage;
    // ResultOwner frees it exactly once after this bounded owned copy.
    let raw = unsafe { result.pointer.as_ref() };
    if raw.queryRawResponse.is_null()
        || !(if tcp { 14..=65537 } else { 12..=65535 }).contains(&raw.queryRawResponseSize)
    {
        return Err(io::Error::from_raw_os_error(if raw.queryStatus != 0 {
            raw.queryStatus
        } else {
            13
        }));
    }
    let wire = unsafe {
        std::slice::from_raw_parts(raw.queryRawResponse, raw.queryRawResponseSize as usize)
    };
    if tcp {
        if usize::from(u16::from_be_bytes(wire[..2].try_into().unwrap())) != wire.len() - 2 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(wire[2..].to_vec())
    } else {
        Ok(wire.to_vec())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn system_name_service_resolves_only_the_requested_family() {
        let v4 = resolve_host("localhost", false).unwrap();
        let v6 = resolve_host("::1", true).unwrap();
        assert!(
            !v4.is_empty()
                && v4
                    .iter()
                    .all(|address| address.is_ipv4() && address.is_loopback())
        );
        assert!(
            !v6.is_empty()
                && v6
                    .iter()
                    .all(|address| address.is_ipv6() && address.is_loopback())
        );
    }
    fn question() -> Vec<u8> {
        let mut packet = vec![0x23, 0x45, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0];
        for label in ["trames-native", "test"] {
            packet.push(label.len() as u8);
            packet.extend_from_slice(label.as_bytes());
        }
        packet.extend_from_slice(&[0, 0, 16, 0, 1]);
        packet
    }
    fn custom_server(ip: Ipv4Addr) -> DNS_CUSTOM_SERVER {
        // Leave the custom server port unspecified for the native DNS port.
        // DnsQueryRaw rejected the test server's ephemeral destination port.
        let address = socket2::SockAddr::from(std::net::SocketAddr::from((ip, 0)));
        let mut server = DNS_CUSTOM_SERVER {
            dwServerType: DNS_CUSTOM_SERVER_TYPE_UDP,
            ..Default::default()
        };
        unsafe {
            std::ptr::copy_nonoverlapping(
                address.as_ptr().cast::<u8>(),
                (&raw mut server.Anonymous2).cast(),
                address.len() as usize,
            );
        }
        server
    }
    fn txt_reply(mut packet: Vec<u8>) -> Vec<u8> {
        packet[2] = 0x81;
        packet[3] = 0x80;
        packet[6..8].copy_from_slice(&1u16.to_be_bytes());
        packet.extend_from_slice(&[
            0xc0, 0x0c, 0, 16, 0, 1, 0, 0, 0, 1, 0, 4, 3, b'w', b'i', b'n',
        ]);
        packet
    }
    fn assert_reply(tcp: bool, responder: std::thread::JoinHandle<()>) {
        let question = question();
        let result = query_with_servers(
            &question,
            Duration::from_secs(3),
            tcp,
            &mut [custom_server(Ipv4Addr::new(127, 0, 0, 251))],
            u64::from(DNS_QUERY_BYPASS_CACHE),
        );
        responder.join().unwrap();
        let reply = result.unwrap();
        assert_eq!(&reply[..2], &question[..2]);
        assert_eq!(&reply[6..8], &[0, 1]);
        assert_eq!(&reply[reply.len() - 4..], &[3, b'w', b'i', b'n']);
    }
    #[test]
    fn raw_udp_resolver_preserves_txt_wire_data_from_the_original_server() {
        let server = std::net::UdpSocket::bind((Ipv4Addr::new(127, 0, 0, 251), 53)).unwrap();
        server
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let responder = std::thread::spawn(move || {
            let mut packet = [0; 2048];
            let (length, peer) = server.recv_from(&mut packet).unwrap();
            server
                .send_to(&txt_reply(packet[..length].to_vec()), peer)
                .unwrap();
        });
        assert_reply(false, responder);
    }
    #[test]
    fn raw_tcp_resolver_preserves_framing_and_the_original_records() {
        use std::io::{Read, Write};
        let server = std::net::TcpListener::bind((Ipv4Addr::new(127, 0, 0, 251), 53)).unwrap();
        // Use the native readiness wait to bound accept, including a failed API
        // submission, so this test never leaves an unanswered listener thread.
        let responder = std::thread::spawn(move || {
            let mut source = crate::pollfd {
                fd: server.as_raw_fd(),
                events: crate::POLLIN,
                revents: 0,
            };
            assert_eq!(unsafe { crate::poll(&mut source, 1, 3000) }, 1);
            let (mut stream, _) = server.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut length = [0; 2];
            stream.read_exact(&mut length).unwrap();
            let mut packet = vec![0; usize::from(u16::from_be_bytes(length))];
            stream.read_exact(&mut packet).unwrap();
            let reply = txt_reply(packet);
            stream
                .write_all(&(reply.len() as u16).to_be_bytes())
                .unwrap();
            stream.write_all(&reply).unwrap();
        });
        assert_reply(true, responder);
    }
    #[test]
    fn negative_raw_reply_keeps_the_original_question_and_server_rcode() {
        let ip = Ipv4Addr::new(127, 0, 0, 249);
        let server = std::net::UdpSocket::bind((ip, 53)).unwrap();
        server
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let responder = std::thread::spawn(move || {
            let mut bytes = [0; 2048];
            let (length, peer) = server.recv_from(&mut bytes).unwrap();
            let mut packet = bytes[..length].to_vec();
            packet[2] = 0x81;
            packet[3] = 0x83;
            server.send_to(&packet, peer).unwrap();
        });
        let question = question();
        let result = query_with_servers(
            &question,
            Duration::from_secs(3),
            false,
            &mut [custom_server(ip)],
            u64::from(DNS_QUERY_BYPASS_CACHE),
        );
        responder.join().unwrap();
        let reply = result.unwrap();
        assert_eq!(&reply[..2], &question[..2]);
        assert_eq!(reply[3] & 15, 3);
        assert_eq!(&reply[12..], &question[12..]);
    }
    #[test]
    fn raw_query_cancels_at_the_original_deadline_without_waiting_for_a_dns_retry() {
        let _server = std::net::UdpSocket::bind((Ipv4Addr::new(127, 0, 0, 250), 53)).unwrap();
        let began = std::time::Instant::now();
        let error = query_with_servers(
            &question(),
            Duration::from_millis(30),
            false,
            &mut [custom_server(Ipv4Addr::new(127, 0, 0, 250))],
            u64::from(DNS_QUERY_BYPASS_CACHE),
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(began.elapsed() < Duration::from_secs(1));
    }
}
