//! A caller-driven, `#![no_std]` IP-layer transport stack in pure safe Rust.
//!
//! All packets, routing policy, and monotonic timestamps are supplied by the
//! embedding application; the library opens no host sockets and starts no
//! threads.
//!
//! # Overview
//!
//! - [`device`]: Layer-3 [`device::Device`] trait, packet metadata, retry
//!   backpressure, [`device::Batch`], [`device::coalesce`], TCP/UDP segmentation
//!   and opt-in [`device::FqCodel`] scheduling.
//! - [`iface`]: Event-driven [`iface::Interface`], generational
//!   [`iface::SocketSet`], [`iface::Forwarder`] flow admission, and opt-in
//!   [`iface::VirtualTcp`] private links. [`iface::QueueMap`] steers flows.
//! - [`socket`]: TCP (SACK, timestamps, window scaling, Reno/CUBIC, optional BBR, validated
//!   `TIME_WAIT` reuse), UDP, ICMP, and raw IP sockets.
//! - [`storage`]: Bounded byte/record queues and ring buffers.
//! - Optional `async` for a single-owner `asynchronous::Stack` with TCP and
//!   UDP operations, or a borrow-based driver for multiplexing handles.
//! - Optional `multicast` feature for IGMP, MLD and shared UDP delivery.
//! - Optional `routing` feature for multiple links, policy routing and
//!   IPv4 and IPv6 unicast forwarding.
//! - Optional `dns` for unicast resolution and connection racing, and
//!   `mdns` for link-local DNS and service discovery.
//! - [`time`]: Monotonic [`time::Instant`] and [`time::Duration`] types.
//! - [`wire`]: Re-export of [`trames_tcpip_wire`].
#![no_std]
#![forbid(unsafe_code)]
extern crate alloc;
pub use trames_tcpip_wire as wire;
#[cfg(feature = "async")]
pub mod asynchronous;
pub mod device;
#[cfg(feature = "dns")]
pub mod dns;
mod errors;
#[cfg(feature = "ethernet")]
pub mod ethernet;
pub mod iface;
#[cfg(feature = "mdns")]
pub mod mdns;
#[cfg(feature = "multicast")]
pub mod multicast;
#[cfg(feature = "routing")]
pub mod routing;
pub mod socket;
pub mod storage;
pub mod time;
