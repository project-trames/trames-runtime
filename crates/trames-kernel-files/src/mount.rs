// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux mount ABI shared by Hosted and the in-Guest namespace.
pub mod propagation;
/// Initial fs.mount-max, charged per mount namespace.
pub const DEFAULT_MOUNT_MAX: u32 = 100_000;
pub const MS_RDONLY: u64 = 1;
pub const MS_NOSUID: u64 = 2;
pub const MS_NODEV: u64 = 4;
pub const MS_NOEXEC: u64 = 8;
pub const MS_NOSYMFOLLOW: u64 = 256;
pub const MS_NOATIME: u64 = 1 << 10;
pub const MS_NODIRATIME: u64 = 1 << 11;
pub const MS_STRICTATIME: u64 = 1 << 24;
pub const MS_LAZYTIME: u64 = 1 << 25;
pub const ATIME_FLAGS: u64 = MS_NOATIME | MS_NODIRATIME | MS_RELATIME;
pub const MS_RELATIME: u64 = 1 << 21;

pub const ATTRS: u64 = MS_RDONLY | MS_NOSUID | MS_NODEV | MS_NOEXEC | MS_NOSYMFOLLOW | ATIME_FLAGS;
pub const REMOUNT: u64 = 32;
pub const BIND: u64 = 4096;
pub const FORCE: u64 = 1;
pub const DETACH: u64 = 2;
pub const NOFOLLOW: u64 = 8;

pub struct Options {
    pub flags: u64,
    pub preserve_atime: bool,
    pub strict_atime: bool,
}
pub fn normalize(mut flags: u64) -> Options {
    if flags & 0xffff0000 == 0xc0ed0000 {
        flags &= 0xffff;
    }
    flags &= !0x8000; // MS_SILENT
    let preserve_atime = flags & (ATIME_FLAGS | MS_STRICTATIME) == 0;
    let strict_atime = flags & MS_STRICTATIME != 0;
    if strict_atime {
        flags &= !(MS_STRICTATIME | MS_NOATIME | MS_RELATIME);
    }
    Options {
        flags,
        preserve_atime,
        strict_atime,
    }
}
pub fn valid_umount(flags: u64) -> bool {
    // Local filesystems have no transport to abort. FORCE does not
    // override their busy checks and is independent of lazy detachment.
    flags & !(FORCE | DETACH | NOFOLLOW) == 0
}
pub fn statfs_flags(flags: u64) -> u64 {
    32 | (flags & (MS_RDONLY | MS_NOSUID | MS_NODEV | MS_NOEXEC | MS_NOATIME | MS_NODIRATIME))
        | if flags & MS_RELATIME != 0 { 4096 } else { 0 }
        | if flags & MS_NOSYMFOLLOW != 0 { 8192 } else { 0 }
}

/// Mount attributes use a different bit layout from legacy mount(2).
/// Decode once before either owner checks writers or publishes a change.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct Attributes {
    pub set: u64,
    pub clear: u64,
    pub propagation: u64,
    pub idmap: bool,
}
const ATIME: u64 = 0x70;
const IDMAP: u64 = 0x100000;
const NOSYMFOLLOW: u64 = 0x200000;
fn ordinary(attrs: u64) -> u64 {
    attrs & 15
        | if attrs & 0x80 != 0 { MS_NODIRATIME } else { 0 }
        | if attrs & NOSYMFOLLOW != 0 {
            MS_NOSYMFOLLOW
        } else {
            0
        }
}
impl Attributes {
    pub fn decode(set: u64, clear: u64, propagation: u64) -> Result<Self, crate::Errno> {
        if (set | clear) & !(0xff | IDMAP | NOSYMFOLLOW) != 0
            || clear & IDMAP != 0
            || propagation != 0 && propagation::Change::decode(propagation).is_err()
        {
            return Err(crate::Errno(22));
        }
        let (on, off) = match (set & ATIME, clear & ATIME) {
            (0, 0) => (0, 0),
            (0, ATIME) => (MS_RELATIME, MS_NOATIME | MS_RELATIME),
            (0x10, ATIME) => (MS_NOATIME, MS_NOATIME | MS_RELATIME),
            (0x20, ATIME) => (0, MS_NOATIME | MS_RELATIME),
            _ => return Err(crate::Errno(22)),
        };
        Ok(Self {
            set: ordinary(set) | on,
            clear: ordinary(clear) | off,
            propagation,
            idmap: set & IDMAP != 0,
        })
    }
    pub fn is_empty(&self) -> bool {
        self.set == 0 && self.clear == 0 && self.propagation == 0 && !self.idmap
    }
}

pub fn fsmount_flags(flags: u32, attrs: u32) -> Result<u64, crate::Errno> {
    let a = u64::from(attrs);
    if flags & !1 != 0 || a & !(0xbf | NOSYMFOLLOW) != 0 {
        return Err(crate::Errno(22));
    }
    Attributes::decode(a, ATIME, 0).map(|v| v.set)
}

/// The currently supported filesystems consume flags and strings.
/// Binary, path and fd parameters cannot be treated as C strings.
pub fn valid_config(fd: u32, cmd: u32, key: u64, value: u64, aux: i32) -> bool {
    (fd as i32) >= 0
        && aux == 0
        && match cmd {
            0 => key != 0 && value == 0,
            1 => key != 0 && value != 0,
            6..=8 => key == 0 && value == 0,
            _ => false,
        }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn descriptor_flags_and_attribute_updates() {
        assert_eq!(fsmount_flags(0, 0), Ok(MS_RELATIME));
        assert_eq!(
            fsmount_flags(1, 0x20009f),
            Ok(15 | MS_NOATIME | MS_NODIRATIME | MS_NOSYMFOLLOW)
        );
        for a in [0x40, 0x30, 0x100, 0x100000, u32::MAX] {
            assert!(fsmount_flags(0, a).is_err());
        }
        assert!(fsmount_flags(2, 0).is_err());
        assert!(Attributes::decode(0x10, 0, 0).is_err());
        assert!(Attributes::decode(0, IDMAP, 0).is_err());
        assert!(Attributes::decode(0, 0, 0x60000).is_err());
        let change = Attributes::decode(0x20 | IDMAP, ATIME, 0x40000).unwrap();
        assert_eq!(
            (change.set, change.clear, change.idmap),
            (0, MS_RELATIME | MS_NOATIME, true)
        );
        assert!(Attributes::decode(0, 0, 0).unwrap().is_empty());
    }
    #[test]
    fn config_argument_shapes() {
        assert!(!valid_config(u32::MAX, 6, 0, 0, 0));
        for cmd in 0..=9 {
            for bits in 0..8 {
                assert_eq!(
                    valid_config(0, cmd, bits & 1, bits & 2, (bits & 4) as i32),
                    matches!((cmd, bits), (0, 1) | (1, 3) | (6..=8, 0))
                );
            }
        }
    }
    #[test]
    fn mount_abi() {
        let old = normalize(0xc0ed800e);
        assert_eq!(old.flags, 14);
        assert!(old.preserve_atime);
        let strict = normalize(MS_STRICTATIME | MS_NOATIME | MS_RELATIME | MS_NODIRATIME);
        assert!(strict.strict_atime && !strict.preserve_atime);
        assert_eq!(strict.flags, MS_NODIRATIME);
        assert_eq!(
            statfs_flags(MS_RELATIME | MS_NODEV | MS_NOSYMFOLLOW | REMOUNT),
            32 | 4 | 4096 | 8192
        );
        for flags in 0..16 {
            assert_eq!(valid_umount(flags), matches!(flags, 0..=3 | 8..=11));
        }
    }
}
