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

/// Shared wakeup and completion ring (2 pages, cacheline-separated cursors).
/// Zero-initialized RAM starts ready with `suppressed = 0` so the first event
/// always raises an IRQ. Subsequent bursts coalesce until the Guest drains and
/// re-arms.
pub const WAKE_RING_BYTES: usize = 8192;
pub const WAKE_RING_SLOTS: usize = 252;
pub const WAKE_FLAG_DONE: u32 = 1;
pub const WAKE_FLAG_RETIRE_RAM: u32 = 2;
pub const WAKE_RECORD_BYTES: usize = 32;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WakeItem {
    pub token: u64,
    pub value: u64,
    pub clean_device: u64,
    pub flags: u32,
}

impl WakeItem {
    pub fn wake(token: u64) -> Self {
        Self {
            token,
            value: 0,
            clean_device: u64::MAX,
            flags: 0,
        }
    }
    pub fn done(token: u64, value: u64, clean_device: u64) -> Self {
        Self {
            token,
            value,
            clean_device,
            flags: WAKE_FLAG_DONE,
        }
    }
    pub fn to_le_bytes(self) -> [u8; WAKE_RECORD_BYTES] {
        let mut out = [0u8; WAKE_RECORD_BYTES];
        out[0..8].copy_from_slice(&self.token.to_le_bytes());
        out[8..16].copy_from_slice(&self.value.to_le_bytes());
        out[16..24].copy_from_slice(&self.clean_device.to_le_bytes());
        out[24..28].copy_from_slice(&self.flags.to_le_bytes());
        out
    }
    pub fn from_le_bytes(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < WAKE_RECORD_BYTES {
            return None;
        }
        Some(Self {
            token: u64::from_le_bytes(bytes[0..8].try_into().ok()?),
            value: u64::from_le_bytes(bytes[8..16].try_into().ok()?),
            clean_device: u64::from_le_bytes(bytes[16..24].try_into().ok()?),
            flags: u32::from_le_bytes(bytes[24..28].try_into().ok()?),
        })
    }
}

#[repr(C, align(32))]
struct WakeSlot {
    token: core::sync::atomic::AtomicU64,
    value: core::sync::atomic::AtomicU64,
    clean_device: core::sync::atomic::AtomicU64,
    flags: core::sync::atomic::AtomicU32,
    _reserved: core::sync::atomic::AtomicU32,
}

#[repr(C, align(4096))]
pub struct WakeRing {
    // Producer cacheline (written only by Host under its delivery lock).
    tail: core::sync::atomic::AtomicU64,
    spilled: core::sync::atomic::AtomicU32,
    _pad0: [u8; 52],
    // Consumer cacheline (written by Guest + IRQ suppression handshake).
    head: core::sync::atomic::AtomicU64,
    suppressed: core::sync::atomic::AtomicU32,
    active: core::sync::atomic::AtomicU32,
    _pad1: [u8; 48],
    slots: [WakeSlot; WAKE_RING_SLOTS],
}
const _: () = assert!(core::mem::size_of::<WakeSlot>() == 32);
const _: () = assert!(core::mem::size_of::<WakeRing>() == WAKE_RING_BYTES);

#[derive(Debug, PartialEq, Eq)]
pub struct WakeRingFull;

/// One consumer owns delivery, including spill recovery. Another IRQ
/// records a recheck instead of waiting for an interrupted CPU. This
/// state belongs to the consumer, never to the shared wire image.
#[derive(Default)]
pub struct WakeConsumer(core::sync::atomic::AtomicU8);

impl WakeConsumer {
    pub fn service(&self, ring: &WakeRing, mut deliver: impl FnMut(&[WakeItem], bool)) {
        use core::sync::atomic::Ordering::{AcqRel, Acquire, Relaxed};
        const IDLE: u8 = 0;
        const DRAINING: u8 = 1;
        const AGAIN: u8 = 2;
        // A consumer may have caught the producer between publishing tail
        // and suppressing notifications. That final IRQ must still rearm.
        if ring.suppressed.load(Acquire) == 0
            && ring.tail.load(Acquire) == ring.head.load(Relaxed)
            && ring.spilled.load(Acquire) == 0
        {
            return;
        }
        if self.0.swap(AGAIN, AcqRel) != IDLE {
            return;
        }
        let mut batch = [WakeItem::default(); 16];
        loop {
            self.0.swap(DRAINING, AcqRel);
            loop {
                let (n, more) = ring.drain_batch(&mut batch);
                if n != 0 || more == Some(true) {
                    deliver(&batch[..n], more == Some(true));
                }
                if more.is_none() {
                    break;
                }
            }
            if self
                .0
                .compare_exchange(DRAINING, IDLE, AcqRel, Relaxed)
                .is_ok()
            {
                break;
            }
        }
    }
    pub const fn new() -> Self {
        Self(core::sync::atomic::AtomicU8::new(0))
    }
}

impl WakeRing {
    /// Called once by the Guest during device attach to opt into WakeRing delivery.
    pub fn activate(&self) {
        self.active.store(1, core::sync::atomic::Ordering::Release);
    }

    /// True once the Guest has activated WakeRing consumption.
    pub fn is_active(&self) -> bool {
        self.active.load(core::sync::atomic::Ordering::Acquire) != 0
    }

    /// Publish one item from the serialized host producer. Returns `Ok(notify)`
    /// where `notify` is true iff the producer must raise a physical IRQ, or
    /// `Err(WakeRingFull)` if the ring is full and the caller must spill to host memory.
    pub fn push(&self, item: WakeItem) -> Result<bool, WakeRingFull> {
        use core::sync::atomic::{
            fence,
            Ordering::{Acquire, Relaxed, Release, SeqCst},
        };
        debug_assert_ne!(item.token, 0);
        let tail = self.tail.load(Relaxed);
        let head = self.head.load(Acquire);
        if tail.wrapping_sub(head) >= WAKE_RING_SLOTS as u64 {
            return Err(WakeRingFull);
        }
        let slot = &self.slots[(tail % WAKE_RING_SLOTS as u64) as usize];
        slot.token.store(item.token, Relaxed);
        slot.value.store(item.value, Relaxed);
        slot.clean_device.store(item.clean_device, Relaxed);
        slot.flags.store(item.flags, Relaxed);
        self.tail.store(tail.wrapping_add(1), Release);
        fence(SeqCst);
        Ok(self.suppressed.swap(1, Relaxed) == 0)
    }

    /// Mark host spill pending. Returns true iff the producer must raise an IRQ.
    pub fn mark_spilled(&self) -> bool {
        use core::sync::atomic::{
            fence,
            Ordering::{Relaxed, Release, SeqCst},
        };
        self.spilled.store(1, Release);
        fence(SeqCst);
        self.suppressed.swap(1, Relaxed) == 0
    }

    /// Drain up to `out.len()` items from the ring. Caller serializes consumer
    /// access across Guest vCPUs. Returns `(count, more_or_spilled)` where the
    /// second element is `None` if drained and re-armed cleanly, `Some(false)`
    /// if more ring entries remain, or `Some(true)` if host spill must be read.
    pub fn drain_batch(&self, out: &mut [WakeItem]) -> (usize, Option<bool>) {
        use core::sync::atomic::{
            fence,
            Ordering::{Acquire, Relaxed, Release, SeqCst},
        };
        let mut head = self.head.load(Relaxed);
        let tail = self.tail.load(Acquire);
        let mut count = 0;
        while head != tail && count < out.len() {
            let slot = &self.slots[(head % WAKE_RING_SLOTS as u64) as usize];
            out[count] = WakeItem {
                token: slot.token.load(Relaxed),
                value: slot.value.load(Relaxed),
                clean_device: slot.clean_device.load(Relaxed),
                flags: slot.flags.load(Relaxed),
            };
            head = head.wrapping_add(1);
            count += 1;
        }
        if count != 0 {
            self.head.store(head, Release);
        }
        if head != tail {
            return (count, Some(false));
        }
        if self.spilled.swap(0, Acquire) != 0 {
            return (count, Some(true));
        }
        // Re-arm IRQ delivery and recheck both tail and spill after SeqCst barrier.
        self.suppressed.store(0, Relaxed);
        fence(SeqCst);
        if self.tail.load(Acquire) != head {
            self.suppressed.store(1, Relaxed);
            return (count, Some(false));
        }
        if self.spilled.swap(0, Acquire) != 0 {
            self.suppressed.store(1, Relaxed);
            return (count, Some(true));
        }
        (count, None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reentrant_irq_cedes_delivery_and_preserves_spill_order() {
        // SAFETY: the wire layout consists of atomic integers and padding.
        let ring = unsafe { alloc::boxed::Box::<WakeRing>::new_zeroed().assume_init() };
        let owner = WakeConsumer::new();
        let mut observed = alloc::vec::Vec::new();
        ring.suppressed
            .store(1, core::sync::atomic::Ordering::Relaxed);
        owner.service(&ring, |_, _| panic!("unrelated interrupt"));
        assert_eq!(ring.push(WakeItem::wake(1)), Ok(true));
        owner.service(&ring, |items, spill| {
            observed.extend(items.iter().map(|item| item.token));
            if spill {
                observed.push(0);
            }
            if observed == [1] {
                assert_eq!(ring.push(WakeItem::wake(2)), Ok(true));
                ring.mark_spilled();
                owner.service(&ring, |_, _| panic!("concurrent consumer"));
            }
        });
        assert_eq!(observed, [1, 2, 0]);
        assert_eq!(ring.push(WakeItem::wake(3)), Ok(true));
        owner.service(&ring, |items, _| assert_eq!(items[0].token, 3));
    }

    #[test]
    fn wake_ring_coalesces_irqs_wraps_and_rearms_cleanly() {
        // SAFETY: every field is atomic or padding with valid zero state.
        let ring = unsafe { alloc::boxed::Box::<WakeRing>::new_zeroed().assume_init() };
        assert_eq!(ring.push(WakeItem::wake(1)), Ok(true));
        assert_eq!(ring.push(WakeItem::done(2, 0, 99)), Ok(false));
        assert_eq!(ring.push(WakeItem::done(3, 2, u64::MAX)), Ok(false));

        let mut buf = [WakeItem::default(); 2];
        let (n, more) = ring.drain_batch(&mut buf);
        assert_eq!((n, more), (2, Some(false)));
        assert_eq!(buf[0], WakeItem::wake(1));
        assert_eq!(buf[1], WakeItem::done(2, 0, 99));

        let (n, more) = ring.drain_batch(&mut buf);
        assert_eq!((n, more), (1, None));
        assert_eq!(buf[0], WakeItem::done(3, 2, u64::MAX));

        // After clean re-arm, next push requests an IRQ again.
        assert_eq!(ring.push(WakeItem::wake(4)), Ok(true));

        // Fill ring completely to verify wrap and overflow signal.
        for i in 1..WAKE_RING_SLOTS {
            assert_eq!(ring.push(WakeItem::wake(100 + i as u64)), Ok(false));
        }
        assert_eq!(ring.push(WakeItem::wake(999)), Err(WakeRingFull));
        assert!(!ring.mark_spilled());

        let mut total = 0;
        let mut saw_spill = false;
        let mut batch = [WakeItem::default(); 16];
        loop {
            let (n, more) = ring.drain_batch(&mut batch);
            total += n;
            match more {
                None => break,
                Some(false) => continue,
                Some(true) => saw_spill = true,
            }
        }
        assert_eq!(total, WAKE_RING_SLOTS);
        assert!(saw_spill);
        assert_eq!(ring.push(WakeItem::wake(1000)), Ok(true));
    }
}
