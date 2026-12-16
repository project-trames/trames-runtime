// SPDX-License-Identifier: GPL-3.0-or-later
//! Bounded asynchronous NDJSON device, isolated per embedding session and open.
//! Native effects require a host reply. Guest uid 0 never grants host authority.
#![no_std]
extern crate alloc;
#[cfg(not(target_os = "none"))]
extern crate std;

use alloc::{sync::Arc, vec::Vec};
use trames_shared::{time::Instant, IoSignal, IoSubscription};

#[cfg(not(target_os = "none"))]
pub mod hash;
#[cfg(not(target_os = "none"))]
mod host;
#[cfg(not(target_os = "none"))]
pub use host::*;

/// Low-frequency host authority. Native API thunks do not use these channels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Channel {
    Info = 0,
    HostControl = 1,
    HostExec = 2,
    Files = 3,
    Ports = 4,
    Mounts = 5,
    Clipboard = 6,
}
impl Channel {
    pub const ALL: [Self; 7] = [
        Self::Info,
        Self::HostControl,
        Self::HostExec,
        Self::Files,
        Self::Ports,
        Self::Mounts,
        Self::Clipboard,
    ];
    pub fn name(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::HostControl => "host-control",
            Self::HostExec => "host-exec",
            Self::Files => "file-transfer",
            Self::Ports => "port-forward",
            Self::Mounts => "mount-control",
            Self::Clipboard => "clipboard",
        }
    }
}

/// A mount exposes the channels granted to its session. A successful open
/// owns one connection across descriptor duplication and rights transfer.
pub trait Device: Send + Sync {
    fn enabled(&self, channel: Channel) -> bool;
    fn connect_channel(&self, channel: Channel) -> Result<Arc<dyn Endpoint>, u32>;
}

/// Local endpoint facade. A device adapter transfers bytes and completion
/// identities only. No descriptor-table or task reference reaches the host.
pub trait Endpoint: Send + Sync {
    fn read(&self, count: usize) -> Result<Vec<u8>, u32>;
    fn write(&self, bytes: &[u8]) -> Result<usize, u32>;
    fn peek(&self, events: u16) -> (u16, [u64; 2]);
    fn poll(&self, events: u16) -> u16 {
        self.peek(events).0
    }
    fn subscribe(&self, signal: &Arc<IoSignal>) -> IoSubscription;
    fn next_deadline(&self) -> Option<Instant>;
}

#[cfg(not(target_os = "none"))]
impl Device for Broker {
    fn enabled(&self, channel: Channel) -> bool {
        self.enabled(channel)
    }
    fn connect_channel(&self, channel: Channel) -> Result<Arc<dyn Endpoint>, u32> {
        Ok(self.connect_channel(channel)?)
    }
}
#[cfg(not(target_os = "none"))]
impl Endpoint for Connection {
    fn read(&self, count: usize) -> Result<Vec<u8>, u32> {
        self.read(count)
    }
    fn write(&self, bytes: &[u8]) -> Result<usize, u32> {
        self.write(bytes)
    }
    fn peek(&self, events: u16) -> (u16, [u64; 2]) {
        self.peek(events)
    }
    fn subscribe(&self, signal: &Arc<IoSignal>) -> IoSubscription {
        self.subscribe(signal)
    }
    fn next_deadline(&self) -> Option<Instant> {
        self.next_deadline()
    }
}
