// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux mount ABI shared by Hosted and the in-Guest namespace.
pub const MS_RDONLY: u64 = 1;
pub const MS_NOSUID: u64 = 2;
pub const MS_NODEV: u64 = 4;
pub const MS_NOEXEC: u64 = 8;
pub const MS_NOSYMFOLLOW: u64 = 256;
pub const MS_NOATIME: u64 = 1 << 10;
pub const MS_NODIRATIME: u64 = 1 << 11;
pub const MS_STRICTATIME: u64 = 1 << 24;
pub const ATIME_FLAGS: u64 = MS_NOATIME | MS_NODIRATIME | MS_RELATIME;
pub const MS_RELATIME: u64 = 1 << 21;

pub const ATTRS: u64 = MS_RDONLY | MS_NOSUID | MS_NODEV | MS_NOEXEC | MS_NOSYMFOLLOW | ATIME_FLAGS;
pub const REMOUNT: u64 = 32;
pub const BIND: u64 = 4096;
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
    flags & !(DETACH | NOFOLLOW) == 0
}
pub fn statfs_flags(flags: u64) -> u64 {
    32 | (flags & (MS_RDONLY | MS_NOSUID | MS_NODEV | MS_NOEXEC | MS_NOATIME | MS_NODIRATIME))
        | if flags & MS_RELATIME != 0 { 4096 } else { 0 }
        | if flags & MS_NOSYMFOLLOW != 0 { 8192 } else { 0 }
}

#[cfg(test)]
mod tests {
    use super::*;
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
            assert_eq!(valid_umount(flags), matches!(flags, 0 | 2 | 8 | 10));
        }
    }
}
