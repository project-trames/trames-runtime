//! Endpoints own their queues. Addresses and protocol state stay independent
//! of any platform descriptor or scheduler.
use alloc::boxed::Box;
use core::fmt::Debug;
use core::net::{IpAddr, SocketAddr};
pub mod icmp;
pub mod raw;
pub mod tcp;
pub mod udp;

/// Shared ownership for receive filters and error observers.
///
/// This is `Arc` where pointer-width atomic operations are available.
/// On targets without them it is `Rc`, so a socket and all copies of its
/// callbacks must remain on a single execution context.
#[cfg(target_has_atomic = "ptr")]
pub type Shared<T> = alloc::sync::Arc<T>;
/// Single-context ownership of callbacks on targets without pointer atomics.
/// Sockets containing these handles are neither `Send` nor `Sync`.
#[cfg(not(target_has_atomic = "ptr"))]
pub type Shared<T> = alloc::rc::Rc<T>;

pub trait ReceiveFilter: Debug + Send + Sync {
    /// Return the retained prefix, including the transport header. Zero drops.
    fn keep(&self, packet: &[u8]) -> usize;
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Binding {
    pub addr: Option<IpAddr>,
    pub port: u16,
}
impl Binding {
    pub fn matches(self, addr: SocketAddr) -> bool {
        self.port == addr.port()
            && self.addr.is_none_or(|ip| {
                ip == addr.ip() || ip.is_unspecified() && ip.is_ipv4() == addr.is_ipv4()
            })
    }
}
impl From<SocketAddr> for Binding {
    fn from(a: SocketAddr) -> Self {
        Self {
            addr: Some(a.ip()),
            port: a.port(),
        }
    }
}
impl From<(IpAddr, u16)> for Binding {
    fn from((a, port): (IpAddr, u16)) -> Self {
        Self {
            addr: Some(a),
            port,
        }
    }
}
impl From<u16> for Binding {
    fn from(port: u16) -> Self {
        Self { addr: None, port }
    }
}

// Stable flow affinity independent of state-table slot reuse.
pub(crate) fn affinity(source: SocketAddr, target: SocketAddr, salt: u64) -> u64 {
    let mut n = salt ^ 0x84222325cbf29ce4;
    for addr in [source, target] {
        for byte in (match addr.ip() {
            IpAddr::V4(a) => a.to_ipv6_mapped(),
            IpAddr::V6(a) => a,
        })
        .octets()
        .into_iter()
        .chain(addr.port().to_be_bytes())
        {
            n = (n ^ u64::from(byte)).wrapping_mul(0x100000001b3);
        }
    }
    n ^= n >> 33;
    n = n.wrapping_mul(0xff51afd7ed558ccd);
    n ^ (n >> 33)
}

#[derive(Debug)]
pub enum Socket {
    Udp(Box<udp::Socket>),
    Tcp(Box<tcp::Socket>),
    Raw(Box<raw::Socket>),
    Icmp(Box<icmp::Socket>),
}
pub trait TypedSocket: Sized {
    fn get(s: &Socket) -> Option<&Self>;
    fn get_mut(s: &mut Socket) -> Option<&mut Self>;
}
macro_rules! variant {
    ($name:ident,$module:ident) => {
        impl From<$module::Socket> for Socket {
            fn from(socket: $module::Socket) -> Self {
                Self::$name(Box::new(socket))
            }
        }
        impl TypedSocket for $module::Socket {
            fn get(s: &Socket) -> Option<&Self> {
                if let Socket::$name(s) = s {
                    Some(s)
                } else {
                    None
                }
            }
            fn get_mut(s: &mut Socket) -> Option<&mut Self> {
                if let Socket::$name(s) = s {
                    Some(s)
                } else {
                    None
                }
            }
        }
    };
}
variant!(Udp, udp);
variant!(Icmp, icmp);
variant!(Raw, raw);
variant!(Tcp, tcp);

const PMTU_LIFETIME: crate::time::Duration = crate::time::Duration::from_secs(600);
