//! Borrowed packet views, emitters, checksums, and reusable packet storage
//! for Ethernet, IPv4, IPv6, ICMP/ICMPv6, UDP, and TCP.
//!
//! Parsing validates framing and header lengths without forcing checksum
//! verification, allowing callers to choose checksum policy (for example on
//! offloaded or trusted internal links). Truncated ICMP error quotations are
//! parsed separately via [`ip::IpPacket::quoted`].
//!
//! ```
//! use core::net::{IpAddr, Ipv4Addr};
//! use trames_tcpip_wire::{
//!     ip::{IpHeader, IpPacket, UDP},
//!     transport::{Udp, valid_checksum},
//! };
//!
//! let src = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1));
//! let dst = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 2));
//! let udp = Udp { src_port: 12345, dst_port: 4200, payload: b"hello" };
//!
//! let mut wire = [0u8; 20 + 8 + 5];
//! let udp_len = udp.emit(src, dst, &mut wire[20..]).unwrap();
//! IpHeader::new(src, dst, UDP).emit(&mut wire, udp_len).unwrap();
//!
//! let ip = IpPacket::parse(&wire).unwrap();
//! assert!(ip.valid_checksum());
//! assert!(valid_checksum(ip.header.source, ip.header.destination, UDP, ip.payload));
//! assert_eq!(Udp::parse(ip.payload).unwrap().payload, b"hello");
//! ```
#![no_std]
#![forbid(unsafe_code)]
extern crate alloc;
pub mod buf;
pub mod checksum;
pub mod dhcpv4;
pub mod dhcpv6;
pub mod dns;
pub mod domain;
pub mod icmp;
pub mod ip;
pub mod link;
pub mod multicast;
pub mod ndp;
pub mod transport;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Short,
    Invalid,
    TooLarge,
    Unsupported,
    Exhausted,
}
impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Self::Short => "buffer too short",
            Self::Invalid => "invalid input or state",
            Self::TooLarge => "size limit exceeded",
            Self::Unsupported => "unsupported operation",
            Self::Exhausted => "resource exhausted",
        })
    }
}

impl core::error::Error for Error {}

pub type Result<T> = core::result::Result<T, Error>;

fn array<const N: usize>(b: &[u8], i: usize) -> [u8; N] {
    b[i..i + N].try_into().unwrap()
}
fn word(b: &[u8], i: usize) -> u16 {
    u16::from_be_bytes(array(b, i))
}
fn long(b: &[u8], i: usize) -> u32 {
    u32::from_be_bytes(array(b, i))
}
fn put(b: &mut [u8], i: usize, v: u16) {
    b[i..i + 2].copy_from_slice(&v.to_be_bytes())
}
fn put32(b: &mut [u8], i: usize, v: u32) {
    b[i..i + 4].copy_from_slice(&v.to_be_bytes())
}
fn split(b: &[u8], n: usize) -> Result<(&[u8], &[u8])> {
    b.split_at_checked(n).ok_or(Error::Short)
}
