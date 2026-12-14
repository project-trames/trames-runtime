// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux statx and the canonical arm64 stat layout used by both deployments.
//! Providers identify a mount independently of the underlying device.
pub const SIZE: usize = 256;
pub const UNIQUE: u32 = 0x4000;
pub const MOUNT_ID: u32 = 0x1000;
pub const MOUNT_ROOT: u64 = 0x2000;

pub fn valid(flags: u32, mask: u32) -> bool {
    flags & !0x7900 == 0 && flags & 0x6000 != 0x6000 && mask & 0x8000_0000 == 0
}

pub fn encode(
    stat: &[u8; 128],
    mask: u32,
    mount_id: u64,
    unique_id: Option<u64>,
    is_root: bool,
) -> [u8; SIZE] {
    let mut out = [0u8; SIZE];
    let (mount_mask, id) = if mask & UNIQUE != 0 {
        unique_id.map_or((0, 0), |id| (UNIQUE, id))
    } else {
        (MOUNT_ID, mount_id)
    };
    out[..4].copy_from_slice(&(0x7ff | mount_mask).to_le_bytes());
    out[4..8].copy_from_slice(&stat[56..60]);
    out[8..16].copy_from_slice(&(if is_root { MOUNT_ROOT } else { 0 }).to_le_bytes());
    out[56..64].copy_from_slice(&MOUNT_ROOT.to_le_bytes());
    out[16..20].copy_from_slice(&stat[20..24]);
    out[20..24].copy_from_slice(&stat[24..28]);
    out[24..28].copy_from_slice(&stat[28..32]);
    out[28..30].copy_from_slice(&stat[16..18]);
    out[32..40].copy_from_slice(&stat[8..16]);
    out[40..48].copy_from_slice(&stat[48..56]);
    out[48..56].copy_from_slice(&stat[64..72]);
    for (to, from) in [(64, 72), (96, 104), (112, 88)] {
        out[to..to + 8].copy_from_slice(&stat[from..from + 8]);
        out[to + 8..to + 12].copy_from_slice(&stat[from + 8..from + 12]);
    }
    let dev = u64::from_le_bytes(stat[..8].try_into().expect("stat dev"));
    let rdev = u64::from_le_bytes(stat[32..40].try_into().expect("stat rdev"));
    for (offset, value) in [(128, rdev), (136, dev)] {
        let major = ((value >> 8) & 0xfff) | ((value >> 32) & 0xfffff000);
        let minor = (value & 0xff) | ((value >> 12) & 0xffffff00);
        out[offset..offset + 4].copy_from_slice(&(major as u32).to_le_bytes());
        out[offset + 4..offset + 8].copy_from_slice(&(minor as u32).to_le_bytes());
    }
    out[144..152].copy_from_slice(&id.to_le_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_sync_flags_and_unknown_fields() {
        assert!(valid(0x1900, 0x7fff_ffff));
        assert!(valid(0x2000, 0));
        assert!(valid(0x4000, UNIQUE));
        assert!(!valid(0x6000, 0));
        assert!(!valid(0x400, 0));
        assert!(!valid(0, 1 << 31));
    }

    #[test]
    fn distinguish_mount_identity_and_copy_only_supported_fields() {
        let mut stat = [0; 128];
        stat[..8].copy_from_slice(&0x3456_7800_123a_bcdeu64.to_le_bytes());
        stat[32..40].copy_from_slice(&0x103u64.to_le_bytes());
        stat[88..104].fill(1);
        stat[104..120].fill(2);
        let out = encode(&stat, 0, 19, Some(120), true);
        assert_eq!(&out[..4], &0x17ffu32.to_le_bytes());
        assert_eq!(&out[8..16], &MOUNT_ROOT.to_le_bytes());
        assert_eq!(&out[80..96], &[0; 16]);
        assert_eq!(&out[96..108], &[2; 12]);
        assert_eq!(&out[108..112], &[0; 4]);
        assert_eq!(&out[112..124], &[1; 12]);
        assert_eq!(&out[128..132], &1u32.to_le_bytes());
        assert_eq!(&out[132..136], &3u32.to_le_bytes());
        assert_eq!(&out[136..140], &0x3456_7abcu32.to_le_bytes());
        assert_eq!(&out[140..144], &0x8001_23deu32.to_le_bytes());
        assert_eq!(&out[144..152], &19u64.to_le_bytes());
        let unique = encode(&stat, UNIQUE | MOUNT_ID, 19, Some(120), false);
        assert_eq!(&unique[..4], &0x47ffu32.to_le_bytes());
        assert_eq!(&unique[8..16], &[0; 8]);
        assert_eq!(&unique[144..152], &120u64.to_le_bytes());
        let anonymous = encode(&stat, UNIQUE, 19, None, false);
        assert_eq!(&anonymous[..4], &0x7ffu32.to_le_bytes());
        assert_eq!(&anonymous[144..], &[0; 112]);
    }
}
