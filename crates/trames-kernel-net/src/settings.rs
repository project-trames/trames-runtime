// SPDX-License-Identifier: GPL-3.0-or-later
//! Socket buffer limits and independent namespace IP settings.
use crate::{NetError, Result};

/// Linux listen(2) compares the signed syscall argument as an unsigned int.
/// A namespace may adjust this without resizing any established queue.
pub const SOMAXCONN: i32 = 4096;
/// Threshold for eager protocol storage. Larger queues grow with live bytes.
pub const MAX_BUFFER: usize = 256 * 1024;
/// Default sk_sndbuf/sk_rcvbuf and ordinary wmem_max/rmem_max profile.
/// The latter bounds the request, before Linux doubles the advertised value.
pub const DEFAULT_SOCKET_BUFFER: i32 = 212_992;
pub const SOCKET_BUFFER_MAX: usize = 4 * 1024 * 1024;
pub const MAX_TRANSFER: usize = 1024 * 1024;
// Linux treats the requested int as unsigned, clamps it, then doubles it.
pub fn socket_buffer_size(option: u32, value: i32) -> usize {
    let requested = if matches!(option, 32 | 33) {
        value.clamp(0, i32::MAX / 2) as usize
    } else {
        (value as u32 as usize).min(SOCKET_BUFFER_MAX)
    };
    (2 * requested).max(if matches!(option, 8 | 33) { 2304 } else { 4608 })
}

#[derive(Clone, Copy)]
pub enum IpSysctl {
    Somaxconn,
    TcpRecovery,
    AutoFlowLabels,
    BindV6Only,
    Ipv6FragmentTime,
    Ipv6NonlocalBind,
    TcpEcn,
    TcpMtuProbing,
}
/// One namespace owns both sysctls. A concurrent write must validate against
/// the other field as it stands at commit, not against an earlier sample.
pub struct PortSettings(core::sync::atomic::AtomicU64);
impl Default for PortSettings {
    fn default() -> Self {
        Self::new()
    }
}
impl PortSettings {
    pub const fn new() -> Self {
        Self(core::sync::atomic::AtomicU64::new(
            32768 | (60999 << 16) | (1024 << 32),
        ))
    }
    pub fn range(&self) -> [u16; 2] {
        let value = self.0.load(core::sync::atomic::Ordering::Relaxed);
        [value as u16, (value >> 16) as u16]
    }
    pub fn unprivileged(&self) -> u16 {
        (self.0.load(core::sync::atomic::Ordering::Relaxed) >> 32) as u16
    }
    pub fn set_range(&self, low: u16, high: u16) -> Result<()> {
        use core::sync::atomic::Ordering::Relaxed;
        if low == 0 || low > high {
            return Err(NetError(22));
        }
        let range = u64::from(low) | (u64::from(high) << 16);
        self.0
            .try_update(Relaxed, Relaxed, |old| {
                (low >= (old >> 32) as u16).then_some((old & !u64::from(u32::MAX)) | range)
            })
            .map(|_| ())
            .map_err(|_| NetError(22))
    }
    pub fn set_unprivileged(&self, port: u16) -> Result<()> {
        use core::sync::atomic::Ordering::Relaxed;
        self.0
            .try_update(Relaxed, Relaxed, |old| {
                (port <= old as u16)
                    .then_some((old & u64::from(u32::MAX)) | (u64::from(port) << 32))
            })
            .map(|_| ())
            .map_err(|_| NetError(22))
    }
}
pub struct IpSettings {
    knobs: [core::sync::atomic::AtomicI32; 8],
    pub ports: PortSettings,
}
impl Default for IpSettings {
    fn default() -> Self {
        Self::new()
    }
}
impl IpSettings {
    pub const fn new() -> Self {
        use core::sync::atomic::AtomicI32;
        Self {
            ports: PortSettings::new(),
            knobs: [
                AtomicI32::new(SOMAXCONN),
                AtomicI32::new(1),
                AtomicI32::new(1),
                AtomicI32::new(0),
                AtomicI32::new(60),
                AtomicI32::new(0),
                AtomicI32::new(2), // Accept classic ECN on incoming SYNs.
                AtomicI32::new(1), // Search after repeated large packet loss.
            ],
        }
    }
    pub fn listen_backlog(&self, requested: u32) -> u32 {
        requested.min(self.get(IpSysctl::Somaxconn) as u32)
    }
    pub fn get(&self, knob: IpSysctl) -> i32 {
        self.knobs[knob as usize].load(core::sync::atomic::Ordering::Relaxed)
    }
    pub fn set(&self, knob: IpSysctl, value: i32) -> Result<()> {
        let valid = match knob {
            IpSysctl::Somaxconn => value >= 0,
            IpSysctl::TcpRecovery => true,
            IpSysctl::TcpEcn | IpSysctl::TcpMtuProbing => (0..=2).contains(&value),
            IpSysctl::AutoFlowLabels => (0..=3).contains(&value),
            IpSysctl::BindV6Only | IpSysctl::Ipv6NonlocalBind => matches!(value, 0 | 1),
            IpSysctl::Ipv6FragmentTime => value > 0,
        };
        if !valid {
            return Err(NetError(22));
        }
        self.knobs[knob as usize].store(value, core::sync::atomic::Ordering::Relaxed);
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn port_sysctls_share_the_linux_namespace_invariant() {
        let ports = PortSettings::new();
        assert_eq!(ports.range(), [32768, 60999]);
        assert_eq!(ports.unprivileged(), 1024);
        assert_eq!(ports.set_range(1023, 1024), Err(NetError(22)));
        ports.set_unprivileged(0).unwrap();
        assert_eq!(ports.set_range(0, 1), Err(NetError(22)));
        assert_eq!(ports.set_range(2, 1), Err(NetError(22)));
        ports.set_range(1, 65535).unwrap();
        ports.set_range(65535, 65535).unwrap();
        ports.set_unprivileged(65535).unwrap();
        assert_eq!(ports.range(), [65535, 65535]);
        assert_eq!(ports.unprivileged(), 65535);
    }
    #[test]
    fn forced_buffers_use_signed_limits_and_distinct_minima() {
        for (option, minimum) in [(7, 4608), (8, 2304)] {
            let force = option + 25;
            assert_eq!(socket_buffer_size(option, -1), 2 * SOCKET_BUFFER_MAX);
            assert_eq!(socket_buffer_size(option, 1 << 20), 2 << 20);
            assert_eq!(socket_buffer_size(force, -1), minimum);
            assert_eq!(socket_buffer_size(option, 0), minimum);
            assert_eq!(socket_buffer_size(option, 5000), 10_000);
            assert_eq!(socket_buffer_size(force, i32::MAX), i32::MAX as usize - 1);
        }
    }
    #[test]
    fn invalid_setting_keeps_original_value_and_other_namespaces() {
        use IpSysctl::*;
        let net = IpSettings::default();
        let other = IpSettings::default();
        for (knob, default, accepted, bad) in [
            (Somaxconn, SOMAXCONN, 0, -1),
            (AutoFlowLabels, 1, 3, 4),
            (BindV6Only, 0, 1, 2),
            (Ipv6FragmentTime, 60, i32::MAX, 0),
            (Ipv6NonlocalBind, 0, 1, -1),
        ] {
            assert_eq!(net.get(knob), default);
            net.set(knob, accepted).unwrap();
            assert_eq!(net.set(knob, bad), Err(NetError(22)));
            assert_eq!(net.get(knob), accepted);
            assert_eq!(other.get(knob), default);
        }
        assert_eq!(net.listen_backlog(u32::MAX), 0);
        assert_eq!(other.listen_backlog(u32::MAX), SOMAXCONN as u32);
        net.set(Somaxconn, i32::MAX).unwrap();
        assert_eq!(net.listen_backlog(u32::MAX), i32::MAX as u32);
        assert_eq!(net.listen_backlog(5000), 5000);
        assert_eq!(net.get(TcpEcn), 2);
        assert_eq!(net.get(TcpMtuProbing), 1);
        for knob in [TcpEcn, TcpMtuProbing] {
            for value in 0..=2 {
                net.set(knob, value).unwrap();
                assert_eq!(net.get(knob), value);
            }
            assert_eq!(net.set(knob, 3), Err(NetError(22)));
            assert_eq!(net.set(knob, -1), Err(NetError(22)));
            assert_eq!(net.get(knob), 2);
        }
        net.set(TcpRecovery, i32::MIN).unwrap();
        assert_eq!(net.get(TcpRecovery), i32::MIN);
    }
}
