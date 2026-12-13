// SPDX-License-Identifier: GPL-3.0-or-later
//! OFD flags use the runtime's normalized Linux bits, after ABI translation.
//! No flag operation publishes data, endpoint registration or FD membership.
pub mod control;
use core::sync::atomic::{AtomicU32, Ordering::Relaxed};

pub const O_DIRECT: u32 = 0x10000;
pub const O_NOATIME: u32 = 0x40000;
pub const O_NONBLOCK: u32 = 0x800;
pub const O_PATH: u32 = 0x200000;
pub const O_ASYNC: u32 = 0x2000;
pub const O_APPEND: u32 = 0x400;
pub const CHANGEABLE: u32 = O_APPEND | O_NONBLOCK | O_NOATIME | O_ASYNC | O_DIRECT;

/// Mode 3 checks permissions at open but grants neither read nor write.
pub const fn fd_can_read(flags: u32) -> bool {
    flags & (O_PATH | 1) == 0
}

pub const fn fd_can_write(flags: u32) -> bool {
    matches!(flags & (O_PATH | 3), 1 | 2)
}

/// True requests only data durability. O_SYNC strengthens either RWF mode,
/// while RWF_SYNC strengthens O_DSYNC.
pub fn write_sync(flags: u32, requested: Option<bool>) -> Option<bool> {
    if flags & 0x100000 != 0 {
        Some(false)
    } else {
        requested.or_else(|| (flags & 0x1000 != 0).then_some(true))
    }
}

pub struct Status {
    fixed: u32,
    mutable: AtomicU32,
}
impl Status {
    pub fn new(flags: u32) -> Self {
        Self {
            fixed: flags & !CHANGEABLE,
            mutable: AtomicU32::new(flags & CHANGEABLE),
        }
    }
    pub fn get(&self) -> u32 {
        self.fixed | self.mutable.load(Relaxed)
    }
    pub fn path_only(&self) -> bool {
        self.fixed & O_PATH != 0
    }
    /// Caller has checked inode permissions and updated any fasync list.
    /// Ignore unknown and immutable bits from F_SETFL.
    pub fn replace(&self, flags: u32) {
        self.mutable.store(flags & CHANGEABLE, Relaxed);
    }
    fn toggle(&self, bit: u32, enabled: bool) -> u32 {
        if enabled {
            self.mutable.fetch_or(bit, Relaxed)
        } else {
            self.mutable.fetch_and(!bit, Relaxed)
        }
    }
    pub fn set_async(&self, enabled: bool) {
        self.toggle(O_ASYNC, enabled);
    }
    /// Return the old mutable word for mq_getsetattr.
    pub fn swap_nonblocking(&self, enabled: bool) -> Option<u32> {
        (!self.path_only()).then(|| self.toggle(O_NONBLOCK, enabled))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn replacements_and_bit_updates_preserve_open_authority() {
        let status = Status::new(2 | O_APPEND);
        status.set_async(true);
        assert_eq!(status.swap_nonblocking(true), Some(O_APPEND | O_ASYNC));
        status.replace(O_DIRECT | O_PATH | 1 | 0x80000000);
        assert_eq!(status.get(), 2 | O_DIRECT);
        assert!(fd_can_read(status.get()) && fd_can_write(status.get()));
        for mode in [3, O_PATH, O_PATH | 2] {
            assert!(!fd_can_read(mode) && !fd_can_write(mode));
        }
        assert_eq!(Status::new(O_PATH).swap_nonblocking(true), None);
    }
    #[test]
    fn full_sync_wins_in_either_direction() {
        assert_eq!(write_sync(0, None), None);
        assert_eq!(write_sync(0x1000, None), Some(true));
        assert_eq!(write_sync(0x101000, Some(true)), Some(false));
        assert_eq!(write_sync(0x1000, Some(false)), Some(false));
    }
}
