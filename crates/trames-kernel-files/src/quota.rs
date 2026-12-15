// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux quotactl admission for virtual mounts. None of the current
//! superblocks has a block device or a per-ID quota operations table.
//! Mount size / inode budgets are not user, group or project quotas.
use crate::{mount::MS_NODEV, Errno};

const SYNC: u32 = 0x800001;
const QUOTAON: u32 = 0x800002;
const GETFMT: u32 = 0x800004;
const GETINFO: u32 = 0x800005;
const XGETQUOTA: u32 = 0x5803;
const XGETQSTAT: u32 = 0x5805;
const XQUOTASYNC: u32 = 0x5807;
const XGETQSTATV: u32 = 0x5808;
const XGETNEXTQUOTA: u32 = 0x5809;

#[derive(Debug, PartialEq, Eq)]
pub enum Target {
    SyncAll,
    Device { special: u64, file: Option<u64> },
    Descriptor { fd: u32, command: u32 },
}

fn operation(command: u32) -> Result<u32, Errno> {
    if command & 255 >= 3 {
        return Err(Errno(22));
    }
    Ok(command >> 8)
}

/// Do not read either user pointer for a bad quota type or a global call.
/// The fd variant instead checks the raw descriptor *before* the type.
pub fn decode(number: u32, [a, b, _, d, _, _]: [u64; 6]) -> Result<Target, Errno> {
    if number == 443 {
        return Ok(Target::Descriptor {
            fd: a as u32,
            command: b as u32,
        });
    }
    debug_assert_eq!(number, 60);
    let op = operation(a as u32)?;
    if b == 0 {
        return if op == SYNC {
            Ok(Target::SyncAll)
        } else {
            Err(Errno(19))
        };
    }
    Ok(Target::Device {
        special: b,
        file: (op == QUOTAON).then_some(d),
    })
}

/// lookup_bdev checks file type before nodev. A virtual block special
/// file cannot select a host device, even when its device numbers match.
pub fn device(mode: u32, flags: u64) -> Errno {
    if mode & 0o170000 != 0o060000 {
        Errno(15)
    } else if flags & MS_NODEV != 0 {
        Errno(13)
    } else {
        Errno(19)
    }
}

/// Call only after accepting a live descriptor (including O_PATH).
/// Even GETQUOTA and GETNEXTQUOTA may have to allocate on disk. Linux
/// tries mnt_want_write first, then checks s_qcop before authorization
/// or touching the data pointer. Unknown commands also require write.
pub fn descriptor(command: u32, readonly: bool) -> Errno {
    match operation(command) {
        Err(e) => e,
        Ok(
            SYNC | GETFMT | GETINFO | XGETQSTAT | XGETQSTATV | XGETQUOTA | XGETNEXTQUOTA
            | XQUOTASYNC,
        ) => Errno(38),
        Ok(_) if readonly => Errno(30),
        Ok(_) => Errno(38),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn quota_decode_and_device_precedence() {
        assert_eq!(decode(60, [0x80000102, 0, 7, 1, 0, 0]), Ok(Target::SyncAll));
        assert_eq!(decode(60, [0x80000103, 0, 0, 0, 0, 0]), Err(Errno(22)));
        assert_eq!(
            decode(60, [0x80000200, 1, 7, 2, 0, 0]),
            Ok(Target::Device {
                special: 1,
                file: Some(2)
            })
        );
        assert_eq!(decode(60, [0x80000200, 0, 7, 2, 0, 0]), Err(Errno(19)));
        assert_eq!(device(0o020666, MS_NODEV), Errno(15));
        assert_eq!(device(0o060600, MS_NODEV), Errno(13));
        assert_eq!(device(0o060600, 0), Errno(19));
    }
    #[test]
    fn quota_write_admission() {
        for base in [0x800000, 0x5800] {
            for op in 0..=10 {
                for kind in 0..=255 {
                    let cmd = (base + op) << 8 | kind;
                    let read = if base == 0x5800 {
                        matches!(op, 3 | 5 | 7 | 8 | 9)
                    } else {
                        matches!(op, 1 | 4 | 5)
                    };
                    assert_eq!(
                        descriptor(cmd, true),
                        Errno(if kind > 2 {
                            22
                        } else if read {
                            38
                        } else {
                            30
                        })
                    );
                    assert_eq!(
                        descriptor(cmd, false),
                        Errno(if kind > 2 { 22 } else { 38 })
                    );
                }
            }
        }
    }
}
