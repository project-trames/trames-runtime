// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux 7.0 file-cache hints. Both deployments can ignore the hint without
//! moving the offset, faulting data in, or discarding dirty pages.
use crate::{
    status::{fd_can_read, O_PATH},
    Errno,
};

pub fn access(flags: u32, reading: bool) -> Result<(), Errno> {
    if flags & O_PATH != 0 || reading && !fd_can_read(flags) {
        return Err(Errno(9));
    }
    Ok(())
}

/// The caller obtains access and the S_IFMT bits from one live description.
/// readahead forwards size_t count as a signed WILLNEED length. Linux 7.0
/// checks that length, but permits negative offsets and ranges past EOF.
pub fn call(number: u32, args: [u64; 6], kind: u32) -> Result<u64, Errno> {
    match number {
        223 if kind == 0o010000 => return Err(Errno(29)),
        223 if args[3] as u32 <= 5 => {}
        213 if matches!(kind, 0o100000 | 0o060000) => {}
        _ => return Err(Errno(22)),
    }
    if (args[2] as i64) < 0 {
        return Err(Errno(22));
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn access_modes_and_hint_precedence() {
        for mode in 0..=3 {
            assert_eq!(access(mode, true).is_ok(), mode & 1 == 0);
            assert_eq!(access(mode, false), Ok(()));
            for read in [true, false] {
                assert_eq!(access(mode | O_PATH, read), Err(Errno(9)));
            }
        }
        for kind in [
            0, 0o010000, 0o020000, 0o040000, 0o060000, 0o100000, 0o140000,
        ] {
            let mut args = [0, u64::MAX, i64::MAX as u64, 0, u64::MAX, u64::MAX];
            let fifo = kind == 0o010000;
            for code in 0..=6 {
                args[3] = (1 << 32) | code;
                assert_eq!(
                    call(223, args, kind),
                    if fifo {
                        Err(Errno(29))
                    } else if code > 5 {
                        Err(Errno(22))
                    } else {
                        Ok(0)
                    }
                );
                assert_eq!(
                    call(213, args, kind).is_ok(),
                    matches!(kind, 0o060000 | 0o100000)
                );
            }
            args[2] = u64::MAX;
            args[3] = 0;
            assert_eq!(
                call(223, args, kind),
                Err(Errno(if fifo { 29 } else { 22 }))
            );
            assert_eq!(call(213, args, kind), Err(Errno(22)));
        }
    }
}
