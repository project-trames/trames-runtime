// SPDX-License-Identifier: GPL-3.0-or-later
//! Native unprivileged ICMP Echo. Requests own every asynchronous native buffer;
//! a Windows completion wait publishes copied replies without a Rust worker.
use super::fd::{FromRawFd, OwnedFd, RawFd};
use std::{
    ffi::c_void,
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};
use windows_sys::Win32::{
    Foundation::{ERROR_IO_PENDING, INVALID_HANDLE_VALUE},
    NetworkManagement::IpHelper::*,
    Networking::WinSock::{SOCKADDR_IN6, SOCKADDR_INET},
    System::Threading::*,
};
struct Handle {
    raw: isize,
    ipv6: bool,
}
impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            IcmpCloseHandle(self.raw as _);
        }
    }
}
pub struct Icmp(Arc<Handle>);
pub struct Reply {
    pub source: IpAddr,
    pub destination: IpAddr,
    pub data: Vec<u8>,
    pub hop: Option<u8>,
    pub status: u32,
}
#[derive(Clone, Copy)]
pub struct Options {
    pub hop: u8,
    pub traffic_class: u8,
    pub dont_fragment: bool,
}
impl Icmp {
    pub fn new(ipv6: bool) -> io::Result<Self> {
        let handle = unsafe {
            if ipv6 {
                Icmp6CreateFile()
            } else {
                IcmpCreateFile()
            }
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(Arc::new(Handle {
            raw: handle as isize,
            ipv6,
        })))
    }
    /// Accepted work retains its callback (and the caller's original resource
    /// lease) until native completion. No stack pointer or guest pointer escapes.
    pub fn send(
        &self,
        source: IpAddr,
        destination: IpAddr,
        data: &[u8],
        options: Options,
        timeout: Duration,
        complete: Box<dyn FnOnce(io::Result<Reply>) + Send>,
    ) -> io::Result<()> {
        if source.is_ipv6() != self.0.ipv6
            || destination.is_ipv6() != self.0.ipv6
            || data.len() > 65500
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let source = if source.is_unspecified() {
            route_source(destination)?
        } else {
            source
        };
        let event = unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) };
        if event.is_null() {
            return Err(io::Error::last_os_error());
        }
        let mut request = Box::new(Request {
            handle: self.0.clone(),
            _event: unsafe { OwnedFd::from_raw_fd(RawFd::Event(event as isize)) },
            wait: 0,
            data: data.to_vec(),
            reply: vec![0u64; (data.len() + 256).div_ceil(8)].into_boxed_slice(),
            source,
            source_native: socket2::SockAddr::from(SocketAddr::new(source, 0)),
            destination_native: socket2::SockAddr::from(SocketAddr::new(destination, 0)),
            options: IP_OPTION_INFORMATION {
                Ttl: options.hop,
                Tos: options.traffic_class,
                Flags: u8::from(options.dont_fragment) * 2,
                ..Default::default()
            },
            complete: Some(complete),
        });
        let context = (&raw mut *request).cast();
        request.wait = unsafe { CreateThreadpoolWait(Some(completed), context, std::ptr::null()) };
        if request.wait == 0 {
            return Err(io::Error::last_os_error());
        }
        let count = unsafe {
            if self.0.ipv6 {
                Icmp6SendEcho2(
                    self.0.raw as _,
                    event,
                    None,
                    std::ptr::null(),
                    request.source_native.as_ptr().cast::<SOCKADDR_IN6>(),
                    request.destination_native.as_ptr().cast::<SOCKADDR_IN6>(),
                    request.data.as_ptr().cast(),
                    request.data.len() as u16,
                    &request.options,
                    request.reply.as_mut_ptr().cast(),
                    size_of_val(&*request.reply) as u32,
                    timeout.as_millis().min(u128::from(u32::MAX)) as u32,
                )
            } else {
                let IpAddr::V4(source) = source else {
                    unreachable!()
                };
                let IpAddr::V4(destination) = destination else {
                    unreachable!()
                };
                IcmpSendEcho2Ex(
                    self.0.raw as _,
                    event,
                    None,
                    std::ptr::null(),
                    u32::from_ne_bytes(source.octets()),
                    u32::from_ne_bytes(destination.octets()),
                    request.data.as_ptr().cast(),
                    request.data.len() as u16,
                    &request.options,
                    request.reply.as_mut_ptr().cast(),
                    size_of_val(&*request.reply) as u32,
                    timeout.as_millis().min(u128::from(u32::MAX)) as u32,
                )
            }
        };
        if count != 0 {
            request.finish(false);
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(ERROR_IO_PENDING as i32) {
            return Err(error);
        }
        // From this point the native wait owns the allocation. It may complete
        // immediately; access no request field after arming that wait.
        let wait = request.wait;
        let _ = Box::into_raw(request);
        unsafe {
            SetThreadpoolWait(wait, event, std::ptr::null());
        }
        Ok(())
    }
}
struct Request {
    handle: Arc<Handle>,
    _event: OwnedFd,
    wait: PTP_WAIT,
    data: Vec<u8>,
    reply: Box<[u64]>,
    source: IpAddr,
    source_native: socket2::SockAddr,
    destination_native: socket2::SockAddr,
    options: IP_OPTION_INFORMATION,
    complete: Option<Box<dyn FnOnce(io::Result<Reply>) + Send>>,
}
impl Drop for Request {
    fn drop(&mut self) {
        if self.wait != 0 {
            unsafe {
                CloseThreadpoolWait(self.wait);
            }
        }
    }
}
unsafe extern "system" fn completed(
    _: PTP_CALLBACK_INSTANCE,
    context: *mut c_void,
    _: PTP_WAIT,
    _: u32,
) {
    // Exactly one armed one-shot wait owns this original Box. Native completion
    // has released its output buffer before signaling the retained event.
    let request = unsafe { Box::from_raw(context.cast::<Request>()) };
    request.finish(true);
}
impl Request {
    fn finish(mut self: Box<Self>, parse: bool) {
        let result = self.result(parse);
        let complete = self.complete.take();
        // Release the finished native operation before the caller releases its
        // actual endpoint/quota lease from the completion closure.
        drop(self);
        if let Some(complete) = complete {
            complete(result);
        }
    }
    fn result(&mut self, parse: bool) -> io::Result<Reply> {
        let size = size_of_val(&*self.reply) as u32;
        let buffer = self.reply.as_mut_ptr().cast();
        if parse
            && unsafe {
                if self.handle.ipv6 {
                    Icmp6ParseReplies(buffer, size)
                } else {
                    IcmpParseReplies(buffer, size)
                }
            } == 0
        {
            return Err(io::Error::last_os_error());
        }
        let (source, status, data, hop) = if self.handle.ipv6 {
            let reply = unsafe { self.reply.as_ptr().cast::<ICMPV6_ECHO_REPLY_LH>().read() };
            let bytes = unsafe {
                std::slice::from_raw_parts(self.reply.as_ptr().cast::<u8>(), size as usize)
            };
            let offset = size_of::<ICMPV6_ECHO_REPLY_LH>();
            let data = bytes
                .get(offset..offset + self.data.len())
                .ok_or(io::ErrorKind::InvalidData)?
                .to_vec();
            let address = Ipv6Addr::from(reply.Address.sin6_addr.map(u16::from_be));
            (IpAddr::V6(address), reply.Status, data, None)
        } else {
            let reply = unsafe { self.reply.as_ptr().cast::<ICMP_ECHO_REPLY>().read() };
            let start = self.reply.as_ptr() as usize;
            let offset = (reply.Data as usize)
                .checked_sub(start)
                .ok_or(io::ErrorKind::InvalidData)?;
            let end = offset
                .checked_add(usize::from(reply.DataSize))
                .filter(|end| *end <= size as usize)
                .ok_or(io::ErrorKind::InvalidData)?;
            let bytes = unsafe {
                std::slice::from_raw_parts(self.reply.as_ptr().cast::<u8>(), size as usize)
            };
            (
                IpAddr::V4(Ipv4Addr::from(reply.Address.to_ne_bytes())),
                reply.Status,
                bytes[offset..end].to_vec(),
                Some(reply.Options.Ttl),
            )
        };
        Ok(Reply {
            source,
            destination: self.source,
            data,
            hop,
            status,
        })
    }
}
fn route_source(destination: IpAddr) -> io::Result<IpAddr> {
    let destination = socket2::SockAddr::from(SocketAddr::new(destination, 0));
    let mut route = MIB_IPFORWARD_ROW2::default();
    let mut source = SOCKADDR_INET::default();
    let status = unsafe {
        GetBestRoute2(
            std::ptr::null(),
            0,
            std::ptr::null(),
            destination.as_ptr().cast(),
            0,
            &mut route,
            &mut source,
        )
    };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    match unsafe { source.si_family } {
        windows_sys::Win32::Networking::WinSock::AF_INET => {
            Ok(Ipv4Addr::from(unsafe { source.Ipv4.sin_addr.S_un.S_addr }.to_ne_bytes()).into())
        }
        windows_sys::Win32::Networking::WinSock::AF_INET6 => {
            Ok(Ipv6Addr::from(unsafe { source.Ipv6.sin6_addr.u.Byte }).into())
        }
        _ => Err(io::ErrorKind::InvalidData.into()),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn exchange(destination: IpAddr) {
        let icmp = Icmp::new(destination.is_ipv6()).unwrap();
        let (send, receive) = std::sync::mpsc::channel();
        let payload: Vec<_> = (0..192u8).collect();
        let source = if destination.is_ipv6() {
            IpAddr::V6(Ipv6Addr::UNSPECIFIED)
        } else {
            IpAddr::V4(Ipv4Addr::UNSPECIFIED)
        };
        icmp.send(
            source,
            destination,
            &payload,
            Options {
                hop: 37,
                traffic_class: 0,
                dont_fragment: false,
            },
            Duration::from_millis(500),
            Box::new(move |reply| {
                let _ = send.send(reply);
            }),
        )
        .unwrap();
        drop(icmp); // accepted native work owns its original handle and buffers.
        let reply = receive
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();
        assert_eq!(reply.status, 0);
        assert_eq!(reply.source, destination);
        assert_eq!(reply.destination, destination);
        assert_eq!(reply.data, payload);
        if destination.is_ipv4() {
            assert!(reply.hop.is_some_and(|hop| hop > 0));
        }
    }
    #[test]
    fn ipv4_original_native_request_survives_owner_close_and_returns_real_payload() {
        exchange(Ipv4Addr::LOCALHOST.into());
    }
    #[test]
    fn ipv6_original_native_request_survives_owner_close_and_returns_real_payload() {
        exchange(Ipv6Addr::LOCALHOST.into());
    }
}
