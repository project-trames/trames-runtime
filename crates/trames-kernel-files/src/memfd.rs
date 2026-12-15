// SPDX-License-Identifier: GPL-3.0-or-later
//! Anonymous shmem policy. Callers own inode synchronization and the
//! lifetime of mappings that may still acquire write permission.
use crate::Errno;

pub const CAPACITY: u64 = 128 * 1024 * 1024;
pub const NAME_MAX: usize = 249;
pub const CLOEXEC: u32 = 1;
const ALLOW_SEALING: u32 = 2;
const NOEXEC_SEAL: u32 = 8;
const EXEC: u32 = 16;

pub const SEAL: u32 = 1;
pub const SHRINK: u32 = 2;
pub const GROW: u32 = 4;
pub const WRITE: u32 = 8;
pub const FUTURE_WRITE: u32 = 16;
pub const SEAL_EXEC: u32 = 32;
const IMMUTABLE: u32 = SHRINK | GROW | WRITE | FUTURE_WRITE;

pub fn validate_flags(flags: u32) -> Result<(), Errno> {
    // Neither deployment has a hugetlb pool.
    if flags & !(CLOEXEC | ALLOW_SEALING | NOEXEC_SEAL | EXEC) != 0
        || flags & NOEXEC_SEAL != 0 && flags & EXEC != 0
    {
        return Err(Errno(22));
    }
    Ok(())
}

/// Permission bits and initial seals for validated flags. NOEXEC_SEAL
/// also enables subsequent sealing, independent of ALLOW_SEALING.
pub fn initial(flags: u32) -> (u32, u32) {
    if flags & NOEXEC_SEAL != 0 {
        (0o666, SEAL_EXEC)
    } else {
        (0o777, if flags & ALLOW_SEALING != 0 { 0 } else { SEAL })
    }
}

/// Compute all implied bits before the caller checks for writable
/// shared mappings and publishes the new set in one operation.
pub fn addition(current: u32, add: u32, writable: bool, mode: u32) -> Result<u32, Errno> {
    if add & !(SEAL | IMMUTABLE | SEAL_EXEC) != 0 {
        return Err(Errno(22));
    }
    if !writable || current & SEAL != 0 {
        return Err(Errno(1));
    }
    let implied = if add & SEAL_EXEC != 0 && mode & 0o111 != 0 {
        IMMUTABLE
    } else {
        0
    };
    Ok(current | add | implied)
}

pub fn check_mode(seals: u32, old: u32, new: u32) -> Result<(), Errno> {
    if seals & SEAL_EXEC != 0 && (old ^ new) & 0o111 != 0 {
        return Err(Errno(1));
    }
    Ok(())
}

/// Validate the signed LP64 range before looking up the description.
pub fn allocation_end(offset: u64, length: u64) -> Result<u64, Errno> {
    if length == 0 || offset > i64::MAX as u64 || length > i64::MAX as u64 {
        return Err(Errno(22));
    }
    offset
        .checked_add(length)
        .filter(|n| *n <= i64::MAX as u64)
        .ok_or(Errno(27))
}

/// Preallocation preserves existing bytes, even under WRITE. GROW
/// constrains the requested extent, including KEEP_SIZE beyond EOF.
pub fn check_allocation(seals: u32, old: u64, end: u64) -> Result<(), Errno> {
    if seals & GROW != 0 && end > old {
        return Err(Errno(1));
    }
    Ok(())
}

pub fn check_size(seals: u32, old: u64, new: u64) -> Result<(), Errno> {
    if seals & SHRINK != 0 && new < old || seals & GROW != 0 && new > old {
        return Err(Errno(1));
    }
    Ok(())
}

pub fn denies_write(seals: u32) -> bool {
    seals & (WRITE | FUTURE_WRITE) != 0
}

/// shmem admits one page at a time. With GROW, a request crossing
/// EOF can commit earlier pages but none of the page that would grow.
/// This also handles a non-aligned starting offset and a partial EOF.
pub fn write_len(seals: u32, size: u64, at: u64, len: usize) -> Result<usize, Errno> {
    if len == 0 {
        return Ok(0);
    }
    if denies_write(seals) {
        return Err(Errno(1));
    }
    if seals & GROW == 0 || at.saturating_add(len as u64) <= size {
        return Ok(len);
    }
    let limit = size & !(crate::tmpfs::PAGE as u64 - 1);
    if at >= limit {
        return Err(Errno(1));
    }
    Ok((limit - at) as usize)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creation_and_execution_seals() {
        for f in 0..64 {
            assert_eq!(validate_flags(f).is_ok(), f & !27 == 0 && f & 24 != 24);
        }
        assert_eq!(initial(0), (0o777, SEAL));
        assert_eq!(initial(EXEC | ALLOW_SEALING), (0o777, 0));
        assert_eq!(initial(NOEXEC_SEAL), (0o666, SEAL_EXEC));
        assert_eq!(addition(0, SEAL_EXEC, true, 0o100), Ok(62));
        assert_eq!(addition(0, SEAL_EXEC, true, 0o600), Ok(SEAL_EXEC));
        assert_eq!(check_mode(SEAL_EXEC, 0o755, 0o711), Ok(()));
        assert_eq!(check_mode(SEAL_EXEC, 0o755, 0o700), Err(Errno(1)));
    }

    #[test]
    fn seals_are_monotonic_and_resize_is_independent_of_write() {
        assert_eq!(addition(WRITE, GROW, true, 0), Ok(WRITE | GROW));
        assert_eq!(addition(SEAL, 0, true, 0), Err(Errno(1)));
        assert_eq!(addition(0, 64, true, 0), Err(Errno(22)));
        assert_eq!(addition(0, SEAL, false, 0), Err(Errno(1)));
        for s in [WRITE, FUTURE_WRITE] {
            assert_eq!(check_size(s, 1, 2), Ok(()));
            assert_eq!(write_len(s, 2, 0, 1), Err(Errno(1)));
        }
        assert_eq!(write_len(GROW, 2, 0, 2), Ok(2));
        assert_eq!(write_len(GROW, 2, 0, 3), Err(Errno(1)));
        assert_eq!(write_len(GROW, 9000, 100, 8901), Ok(8092));
        assert_eq!(write_len(GROW, 9000, 8192, 809), Err(Errno(1)));
        assert_eq!(write_len(WRITE, 0, 0, 0), Ok(0));
        assert_eq!(check_size(SHRINK, 2, 1), Err(Errno(1)));
        assert_eq!(check_size(SHRINK | GROW, 2, 2), Ok(()));
    }
}
