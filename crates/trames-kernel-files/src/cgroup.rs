// SPDX-License-Identifier: GPL-3.0-or-later
//! Domain limits and control file ABI shared by Hosted and Guest cgroup v2.
use crate::Errno;
pub const MAX_GROUPS: usize = 128;
pub const MAX_DEPTH: usize = 32;
pub const PIDS_FILES: &[(&str, u32)] = &[
    ("pids.current", 0o444),
    ("pids.max", 0o644),
    ("pids.peak", 0o444),
    ("pids.events", 0o444),
    ("pids.events.local", 0o444),
];

pub fn pids_limit(text: &str) -> Result<Option<u64>, Errno> {
    let limit = if text == "max" {
        None
    } else {
        let value = text.strip_prefix('+').unwrap_or(text);
        let (value, radix) = if let Some(value) = value
            .strip_prefix("0x")
            .or_else(|| value.strip_prefix("0X"))
        {
            (value, 16)
        } else if value.len() > 1 && value.starts_with('0') {
            (&value[1..], 8)
        } else {
            (value, 10)
        };
        Some(
            u64::from_str_radix(value, radix)
                .ok()
                .filter(|n| *n <= 4194304)
                .ok_or(Errno(22))?,
        )
    };
    Ok(limit)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pids_base_and_ceiling() {
        for (text, n) in [
            ("max", None),
            ("0", Some(0)),
            ("+012", Some(10)),
            ("0X10", Some(16)),
            ("4194304", Some(4194304)),
        ] {
            assert_eq!(pids_limit(text).unwrap(), n);
        }
        for bad in ["", "-1", "08", "0x", "4194305", "maxx"] {
            assert_eq!(pids_limit(bad).unwrap_err().0, 22);
        }
    }
}
