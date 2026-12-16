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
}
pub struct IpSettings([core::sync::atomic::AtomicI32; 6]);
impl Default for IpSettings {
    fn default() -> Self {
        Self::new()
    }
}
impl IpSettings {
    pub const fn new() -> Self {
        use core::sync::atomic::AtomicI32;
        Self([
            AtomicI32::new(SOMAXCONN),
            AtomicI32::new(1),
            AtomicI32::new(1),
            AtomicI32::new(0),
            AtomicI32::new(60),
            AtomicI32::new(0),
        ])
    }
    pub fn listen_backlog(&self, requested: u32) -> u32 {
        requested.min(self.get(IpSysctl::Somaxconn) as u32)
    }
    pub fn get(&self, knob: IpSysctl) -> i32 {
        self.0[knob as usize].load(core::sync::atomic::Ordering::Relaxed)
    }
    pub fn set(&self, knob: IpSysctl, value: i32) -> Result<()> {
        let valid = match knob {
            IpSysctl::Somaxconn => value >= 0,
            IpSysctl::TcpRecovery => true,
            IpSysctl::AutoFlowLabels => (0..=3).contains(&value),
            IpSysctl::BindV6Only | IpSysctl::Ipv6NonlocalBind => matches!(value, 0 | 1),
            IpSysctl::Ipv6FragmentTime => value > 0,
        };
        if !valid {
            return Err(NetError(22));
        }
        self.0[knob as usize].store(value, core::sync::atomic::Ordering::Relaxed);
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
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
        net.set(TcpRecovery, i32::MIN).unwrap();
        assert_eq!(net.get(TcpRecovery), i32::MIN);
    }
}
