//! A caller-driven, IP-layer transport stack. All clocks and I/O come from the caller.
#![no_std]
#![forbid(unsafe_code)]
extern crate alloc;
pub use trames_tcpip_wire as wire;
pub mod device;
pub mod iface;
pub mod socket;
pub mod storage;
pub mod time;
