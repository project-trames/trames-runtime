//! State local to the responding interface or TCP connection.
use crate::time::Instant;
use core::{
    hash::Hasher,
    net::{IpAddr, SocketAddr},
};

/// Events since interface creation, including returned TCP queue counters.
#[derive(Default, Debug, Clone, Copy, Eq, PartialEq)]
pub struct ProtectionStats {
    pub half_open_recycled: u64,
    pub syn_cookies_sent: u64,
    pub syn_cookies_accepted: u64,
    pub syn_cookies_invalid: u64,
    pub syn_cookies_limited: u64,
    pub resets_limited: u64,
    pub icmp_errors_limited: u64,
    pub echo_replies_limited: u64,
    pub challenges_limited: u64,
    pub reassembly_limited: u64,
}

// One token per PERIOD microseconds. Refilling never arms a poll deadline.
// A full bucket cannot bank a partial interval before its first use.
#[derive(Debug)]
pub(crate) struct Bucket<const BURST: u64, const PERIOD: u64> {
    last: Instant,
    tokens: u64,
}

impl<const B: u64, const P: u64> Default for Bucket<B, P> {
    fn default() -> Self {
        Self {
            last: Instant::ZERO,
            tokens: B,
        }
    }
}

impl<const B: u64, const P: u64> Bucket<B, P> {
    pub(crate) fn allow(&mut self, now: Instant) -> bool {
        let units = now.total_micros().saturating_sub(self.last.total_micros()) / P;
        if units >= B - self.tokens {
            self.tokens = B;
            self.last = self.last.max(now);
        } else {
            self.tokens += units;
            self.last = Instant::from_micros(self.last.total_micros() + units * P);
        }
        if self.tokens == 0 {
            return false;
        }
        self.tokens -= 1;
        true
    }
}

// RFC 9293 section 3.4.1. Encode the ordered wire endpoints without scope IDs,
// flow labels, padding or native endianness. Only opens pay this cost.
// core's deprecated SipHasher is the keyed SipHash-2-4 implementation.
// DefaultHasher has no stable algorithm or explicit 128-bit key API.
#[allow(deprecated)]
pub(crate) fn tuple_hash(
    key: &[u8; 16],
    local: SocketAddr,
    peer: SocketAddr,
) -> core::hash::SipHasher {
    let mut hash = core::hash::SipHasher::new_with_keys(
        u64::from_le_bytes(key[..8].try_into().unwrap()),
        u64::from_le_bytes(key[8..].try_into().unwrap()),
    );
    for endpoint in [local, peer] {
        match endpoint.ip() {
            IpAddr::V4(ip) => {
                hash.write(&[4]);
                hash.write(&ip.octets());
            }
            IpAddr::V6(ip) => {
                hash.write(&[6]);
                hash.write(&ip.octets());
            }
        }
        hash.write(&endpoint.port().to_be_bytes());
    }
    hash
}

pub(super) fn sequence_offset(key: &[u8; 16], local: SocketAddr, peer: SocketAddr) -> u32 {
    tuple_hash(key, local, peer).finish() as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refill_handles_idle_fractional_backward_and_saturated_clocks() {
        let mut bucket = Bucket::<2, 100>::default();
        let at = Instant::from_micros;
        assert!(bucket.allow(at(199)));
        assert!(bucket.allow(at(199)));
        assert!(!bucket.allow(at(200)));
        assert!(!bucket.allow(at(298)));
        assert!(bucket.allow(at(299)));
        assert!(!bucket.allow(at(0)));
        assert!(!bucket.allow(at(398)));
        assert!(bucket.allow(at(399)));
        assert!(bucket.allow(at(u64::MAX)));
        assert!(bucket.allow(at(u64::MAX)));
        assert!(!bucket.allow(at(u64::MAX)));
    }

    #[test]
    fn keyed_wire_tuples_and_fine_clock() {
        use crate::iface::{Config, Interface};
        for (a, b) in [
            ("192.0.2.1:8000", "192.0.2.2:80"),
            ("[2001:db8::1]:8000", "[2001:db8::2]:80"),
        ] {
            let (local, peer) = (a.parse().unwrap(), b.parse().unwrap());
            let key = [7; 16];
            let offset = sequence_offset(&key, local, peer);
            assert_ne!(offset, sequence_offset(&key, peer, local));
            let mut other = key;
            other[15] ^= 1;
            assert_ne!(offset, sequence_offset(&other, local, peer));
            let open = |micros| {
                Interface::new_with_isn_key(Config::default(), Instant::from_micros(micros), key)
                    .context()
                    .initial_sequence(local, peer)
            };
            assert_eq!(open(4).wrapping_sub(open(0)), 1);
            assert_eq!(open(3), open(0));
            let mut iface = Interface::new_with_isn_key(Config::default(), Instant::ZERO, key);
            let cx = iface.context();
            assert_ne!(
                cx.initial_sequence(local, peer),
                cx.initial_sequence(local, peer)
            );
        }
    }
}
