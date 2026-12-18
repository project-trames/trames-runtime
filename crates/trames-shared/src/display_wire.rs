// SPDX-License-Identifier: GPL-3.0-or-later
//! Display operations over a supervisor transfer window. Tokens refer to
//! objects within one device. No Linux fd numbers cross the boundary.
pub const VERSION: u64 = 0x54524d53444c3031;
pub const CONNECT: u64 = 1;
pub const CLOSE: u64 = 2;
pub const SEND: u64 = 3;
pub const RECEIVE: u64 = 4;
pub const PIPE: u64 = 5;
pub const MAP: u64 = 6;
pub const RETIRED: u64 = 7;
pub const SURFACE: u64 = 8;
pub const RESIZE: u64 = 9;
pub const FILE: u64 = 1;
pub const WRITER: u64 = 2;
/// Optional CONNECT, PIPE and RECEIVE handshake. A host that does not
/// implement the hint leaves the request unchanged. Only READ_ARMED
/// promises a new notification before an empty reader needs servicing.
pub const READ_HINT: usize = 15;
pub const WATCH_READ: u64 = 1;
pub const READ_ARMED: u64 = 2;
pub const PORT_SLOTS: usize = 31;
/// Slot zero also notifies retirement. Slots coalesce, never identify a resource.
pub fn slot(id: u64, write: bool) -> usize {
    1 + ((id % PORT_SLOTS as u64) * 2) as usize + usize::from(write)
}

/// Optional notification page. Each nonzero value is an opaque, single
/// direction subscription or a grant awaiting retirement. No guest pointer
/// is passed to a producer. The high summary bit denotes a host spill.
pub const EVENT: usize = 14;
pub const OVERFLOW: u64 = 10;
pub const SPILL: u32 = 63;
const GROUP: usize = 8;
const COUNT: usize = SPILL as usize * GROUP;

#[repr(C, align(4096))]
pub struct EventPage {
    slots: [core::sync::atomic::AtomicU64; COUNT],
}
const _: () = assert!(core::mem::size_of::<EventPage>() == 4096);

impl EventPage {
    /// The monitor serializes publication with interrupt revocation. A
    /// consumer only changes nonempty slots to zero. A page never limits
    /// the number of live objects, only the size of an in-memory batch.
    pub fn publish(&self, token: u64, cursor: &mut usize) -> u32 {
        use core::sync::atomic::Ordering::{Relaxed, Release};
        debug_assert_ne!(token, 0);
        for _ in 0..COUNT {
            let i = *cursor;
            *cursor = (i + 1) % COUNT;
            if self.slots[i].load(Relaxed) == 0 {
                self.slots[i].store(token, Release);
                return (i / GROUP) as u32;
            }
        }
        SPILL
    }

    /// A racing reader may pick up a newer event before its summary bit
    /// is posted. The later empty group requires no request to the monitor.
    pub fn take(&self, mut groups: u64, mut consume: impl FnMut(u64)) {
        use core::sync::atomic::Ordering::{Acquire, Relaxed};
        groups &= !(1 << SPILL);
        while groups != 0 {
            let start = groups.trailing_zeros() as usize * GROUP;
            groups &= groups - 1;
            for slot in &self.slots[start..start + GROUP] {
                if slot.load(Relaxed) != 0 {
                    let token = slot.swap(0, Acquire);
                    if token != 0 {
                        consume(token);
                    }
                }
            }
        }
    }
}
