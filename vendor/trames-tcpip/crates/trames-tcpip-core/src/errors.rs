//! Keep the protocol-specific error types and expose their causes to
//! `core::error::Error` consumers without allocating or requiring std.
use crate::{
    iface::QueueError,
    socket::{tcp::Failure, udp::SendError},
};
use core::{error::Error, fmt};

impl fmt::Display for QueueError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::WrongTable => "TCP queue belongs to another socket table",
            Self::WrongInterface => "TCP queue belongs to another interface",
            Self::Unavailable => "no resident TCP socket at this handle",
            Self::Ineligible => "TCP stream cannot be assigned to a queue",
            Self::Exhausted => "TCP queue has no available handle",
            Self::PendingInput => "TCP queue has unprocessed input",
            Self::PendingOutput => "TCP queue has pending output",
        })
    }
}
impl Error for QueueError {}

impl fmt::Display for crate::socket::tcp::ConnectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InUse => "TCP socket already in use",
            Self::InvalidLocalPort => "TCP local port is zero",
            Self::InvalidRemoteAddress => "TCP destination is unspecified or multicast",
            Self::NoSourceAddress => "no TCP source address for destination",
            Self::AddressFamilyMismatch => "TCP source and destination address families differ",
        })
    }
}
impl Error for crate::socket::tcp::ConnectError {}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::HostUnreachable => "host unreachable",
            Self::NetworkUnreachable => "network unreachable",
            Self::PermissionDenied => "permission denied",
            Self::ProtocolUnreachable => "protocol unreachable",
            Self::ParameterProblem => "IP parameter problem",
            Self::Refused => "connection refused",
            Self::Reset => "connection reset",
            Self::PeerAlreadyClosed => "peer already closed",
            Self::TimedOut => "connection timed out",
        })
    }
}
impl Error for Failure {}

impl fmt::Display for SendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::BufferFull => "UDP send buffer full",
            Self::NoAddress => "missing UDP address",
            Self::TooLarge => "UDP datagram too large",
            Self::InvalidSegment => "invalid UDP segment size",
        })
    }
}
impl Error for SendError {}

#[cfg(feature = "routing")]
impl fmt::Display for crate::routing::Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Invalid => "invalid routing configuration",
            Self::Duplicate => "duplicate routing entry",
            Self::UnknownInterface => "unknown interface",
            Self::InvalidGateway => "invalid gateway",
            Self::InvalidSource => "invalid source address",
            Self::ScopeRequired => "interface scope required",
            Self::Unreachable => "destination unreachable",
            Self::Prohibited => "route prohibited",
            Self::Blackhole => "blackhole route",
        })
    }
}
#[cfg(feature = "routing")]
impl Error for crate::routing::Error {}

#[cfg(feature = "dns")]
impl fmt::Display for crate::dns::Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Configuration => "invalid DNS configuration",
            Self::NoServers => "no DNS servers",
            Self::InvalidQuestion => "invalid DNS question",
            Self::Full => "DNS capacity exhausted",
            Self::NameError => "DNS name does not exist",
            Self::NoData => "no matching DNS records",
            Self::AliasLoop => "DNS alias loop",
            Self::Timeout => "DNS query timed out",
            Self::Server(code) => return write!(f, "DNS response code {code}"),
            Self::Transport => "DNS transport failure",
            Self::NetworkChanged => "DNS network changed",
        })
    }
}
#[cfg(feature = "dns")]
impl Error for crate::dns::Error {}

#[cfg(feature = "dns")]
impl fmt::Display for crate::dns::ConnectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Dns(e) => return e.fmt(f),
            Self::Unreachable => "no reachable endpoint",
            Self::Timeout => "connection attempt timed out",
            Self::NoSocket => "no socket available",
        })
    }
}
#[cfg(feature = "dns")]
impl Error for crate::dns::ConnectError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Dns(e) => Some(e),
            _ => None,
        }
    }
}

#[cfg(feature = "mdns")]
impl fmt::Display for crate::mdns::Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Configuration => "invalid mDNS configuration",
            Self::Full => "mDNS capacity exhausted",
            Self::Busy => "mDNS operation in progress",
            Self::InvalidName => "invalid mDNS name",
            Self::InvalidRecord => "invalid mDNS record",
            Self::TooLarge => "mDNS size limit exceeded",
        })
    }
}
#[cfg(feature = "mdns")]
impl Error for crate::mdns::Error {}

#[cfg(feature = "async")]
impl fmt::Display for crate::asynchronous::Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Timeout => f.write_str("operation timed out"),
            Self::InvalidSocket => f.write_str("invalid socket handle or type"),
            Self::Closed => f.write_str("socket closed"),
            Self::Connection(e) => e.fmt(f),
            Self::Datagram(e) => e.fmt(f),
            Self::Packet(e) => e.fmt(f),
        }
    }
}
#[cfg(feature = "async")]
impl Error for crate::asynchronous::Error {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Connection(e) => Some(e),
            Self::Datagram(e) => Some(e),
            Self::Packet(e) => Some(e),
            _ => None,
        }
    }
}
