// SPDX-License-Identifier: GPL-3.0-or-later
//! Socket buffer limits and independent namespace IP settings.
use crate::{NetError, Result};

pub const MAX_BUFFER: usize = 256 * 1024;
pub const MAX_TRANSFER: usize = 1024 * 1024;
// Linux treats the requested int as unsigned, clamps it, then doubles it.
pub fn socket_buffer_size(option: u32, value: i32) -> usize {
    let requested = if matches!(option, 32 | 33) {
        value.clamp(0, i32::MAX / 2) as usize
    } else {
        (value as u32 as usize).min(MAX_BUFFER / 2)
    };
    (2 * requested).max(if matches!(option, 8 | 33) { 2304 } else { 4608 })
}

#[derive(Clone, Copy)]
pub enum IpSysctl {
    TcpRecovery,
    AutoFlowLabels,
    BindV6Only,
    Ipv6FragmentTime,
    Ipv6NonlocalBind,
}
pub struct IpSettings([core::sync::atomic::AtomicI32; 5]);
impl Default for IpSettings {
    fn default() -> Self {
        Self([1, 1, 0, 60, 0].map(core::sync::atomic::AtomicI32::new))
    }
}
impl IpSettings {
    pub fn get(&self, knob: IpSysctl) -> i32 {
        self.0[knob as usize].load(core::sync::atomic::Ordering::Relaxed)
    }
    pub fn set(&self, knob: IpSysctl, value: i32) -> Result<()> {
        let valid = match knob {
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
            assert_eq!(socket_buffer_size(option, -1), MAX_BUFFER);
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
        net.set(TcpRecovery, i32::MIN).unwrap();
        assert_eq!(net.get(TcpRecovery), i32::MIN);
    }
}
