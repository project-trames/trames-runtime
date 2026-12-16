// SPDX-License-Identifier: GPL-3.0-or-later
//! The kernel-facing, nonblocking side of an external network device.
//! Values and borrows are local to one image. A VM adapter must encode
//! records and buffer offsets, never send these Rust objects across a VM.
use super::*;
use crate::admission::Internet;
use trames_shared::Readiness;

pub struct EchoFrame {
    pub data: Vec<u8>,
    pub address: SocketAddr,
    pub destination: Ipv4Addr,
    pub hop: Option<u8>,
}

/// One handle in a single device session. A local notification is bound
/// before the first sample and survives reuse of the host descriptor.
pub struct Opened {
    pub id: u64,
    pub ready: Arc<Readiness>,
    pub dedicated_echo: bool,
    pub error_queue: bool,
}

// Keep the set of nonblocking operations identical on both sides. Calls
// borrow buffers only until return. Retry and progress belong to the caller.
macro_rules! operations {
    ($emit:ident) => {
        $emit! {
            bind(address: SocketAddr) -> ();
            listen(backlog: i32) -> ();
            connect(address: SocketAddr) -> ();
            take_error() -> Option<u32>;
            address_for(family: u32, idle: bool) -> SocketAddr;
            peer_addr() -> SocketAddr;
            shutdown(how: u32) -> ();
            datagram_readable_bytes() -> usize;
            at_mark() -> bool;
            tcp_readable_bytes() -> usize;
            send_connected(bytes: &[u8]) -> usize;
            send_packet(bytes: &[u8], peer: SocketAddr, source: IpAddr) -> usize;
            send(bytes: &[u8], urgent: bool, address: Option<SocketAddr>) -> usize;
            read_tcp(data: &mut [u8], flags: u32) -> usize;
            receive_datagram(data: &mut [u8], peek: bool, controls: bool) -> (usize, SocketAddr, Option<IpAddr>);
            receive_echo(family: u32, peek: bool) -> EchoFrame;
            receive_error(count: usize, flags: u32, controls: u32) -> Received;
            sample(events: u16, connected: bool) -> u16;
            set_option(family: u32, kind: u32, level: u32, name: u32, value: i32) -> ();
            get_option(family: u32, kind: u32, level: u32, name: u32) -> i32;
            linger() -> Option<Duration>;
            set_linger(value: Option<Duration>) -> ();
            send_buffer_size() -> usize;
            recv_buffer_size() -> usize;
            enable_packet_info(v6: bool, enabled: bool) -> ();
            enable_errors(enabled: bool) -> ();
            tcp_info() -> [u8; 104];
        }
    };
}
#[cfg(not(target_os = "none"))]
mod host;
#[cfg(not(target_os = "none"))]
pub use host::Host;

macro_rules! declare {
    ($($name:ident($($arg:ident: $ty:ty),*) -> $result:ty;)*) => {
        $(fn $name(&self, id: u64, $($arg: $ty),*) -> Result<$result>;)*
    };
}
pub trait Device: Send + Sync {
    fn primary(&self) -> Option<crate::NetworkInfo>;
    fn open(&self, family: u32, request: Internet) -> Result<Opened>;
    fn accept(&self, id: u64) -> Result<(Opened, SocketAddr)>;
    fn close(&self, id: u64);
    fn discard_echo(&self, id: u64);
    fn poll_epoch(&self, id: u64) -> Option<[u64; 2]>;
    /// Exactly one result per input, in order, including duplicates.
    fn ready_many(&self, sockets: &[(u64, u16)]) -> Vec<u16>;
    operations!(declare);
}

#[cfg(target_os = "none")]
static DEVICE: trames_shared::Published<Arc<dyn Device>> = trames_shared::Published::new();

/// Install once during device discovery, before creating namespaces.
#[cfg(target_os = "none")]
pub fn install(provider: Arc<dyn Device>) -> core::result::Result<(), Arc<dyn Device>> {
    DEVICE.set(provider)
}
#[cfg(target_os = "none")]
pub(crate) fn device() -> Option<&'static Arc<dyn Device>> {
    DEVICE.get()
}

#[cfg(any(target_os = "none", test))]
mod client;
#[cfg(target_os = "none")]
pub(crate) use client::ready_many;
#[cfg(target_os = "none")]
pub(super) use client::Projected;
