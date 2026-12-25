// SPDX-License-Identifier: GPL-3.0-or-later
//! Physical user page tables. The hardware entry is the only link
//! between a virtual page and its PFN, including during revocation.
use super::{arch, session, Link, Page, Pin};
use alloc::{sync::Arc, vec::Vec};
use core::{
    ops::Range,
    sync::atomic::{AtomicU64, Ordering::Relaxed},
};
use trames_memory::{HardwareStorage, MemoryError};

// Both variants fit in the existing three PFN payload words. The first
// PTE pins one strong owner, independent of alias count and access mode.
pub(super) enum LeafOwner {
    Storage {
        _owner: Arc<dyn HardwareStorage>,
    },
    Shmem {
        _frame: trames_shared::ResidentFrame,
    },
}

// A PTE owns exactly one PFN pin. This token is materialized only on
// withdrawal, never as a second permanently indexed copy of the leaf.
pub(super) struct LeafPin(pub(super) u64);
impl Drop for LeafPin {
    fn drop(&mut self) {
        let frame = session::ram::descriptor(self.0).expect("pinned user RAM");
        // SAFETY: the old entry was consumed exactly once. Retired pins
        // remain with HardwareUsers until the last old CPU acknowledges.
        let owner = unsafe { frame.unpin::<LeafOwner>() };
        drop(owner);
    }
}

// A branch must not reenter the same-level cache while any CPU could
// follow it from an obsolete parent. Once old *users* have left, Pin still
// delays reuse outside this root until dormant translations have flushed.
pub(super) enum Retired {
    Data {
        _pin: LeafPin,
    },
    Branch {
        pin: Arc<Pin>,
        page: Option<Link>,
        shift: u32,
    },
}
impl Drop for Retired {
    fn drop(&mut self) {
        if let Self::Branch { pin, page, shift } = self {
            pin.retire(page.take().unwrap(), *shift);
        }
    }
}

// Reserve a missing suffix off the table loan. A competing installer
// can shorten the suffix. Return all unused links through the same root:
// one of them may still require a dormant CPU's invalidation.
pub(super) struct Prepared {
    pin: Arc<Pin>,
    links: [Option<Link>; 3],
}
impl Prepared {
    pub(super) fn new(pin: Arc<Pin>, shift: u32) -> Result<Self, MemoryError> {
        Self::to_level(pin, shift, 12)
    }
    pub(super) fn to_level(pin: Arc<Pin>, shift: u32, target: u32) -> Result<Self, MemoryError> {
        let mut batch = Self {
            pin,
            links: [None, None, None],
        };
        for depth in ((target - 12) / 9)..((shift - 12) / 9) {
            batch.links[depth as usize] = Some(batch.pin.branch(12 + depth * 9)?);
        }
        Ok(batch)
    }
    pub(super) fn install<'a>(&mut self, pin: &'a Arc<Pin>, va: u64) -> Table<'a> {
        self.install_to(pin, va, 12)
    }
    pub(super) fn install_to<'a>(&mut self, pin: &'a Arc<Pin>, va: u64, target: u32) -> Table<'a> {
        assert!(Arc::ptr_eq(pin, &self.pin));
        let mut level = Table::root(pin).walk(va);
        while level.shift > target && !level.block(va) {
            let shift = level.shift - 9;
            let child = self.links[((shift - 12) / 9) as usize]
                .take()
                .expect("reserved table level");
            let slot = level.slot(va);
            child.link(slot);
            level.increment();
            level = level.child(arch::descriptor_pa(slot.load(Relaxed), level.shift));
        }
        level
    }
}
impl Drop for Prepared {
    fn drop(&mut self) {
        for (depth, link) in self.links.iter_mut().enumerate() {
            if let Some(page) = link.take() {
                self.pin.retire(page, 12 + depth as u32 * 9);
            }
        }
    }
}

// A borrowed view of one physical table, valid only inside the mm table
// loan. The child kind follows from the parent's level. Root entries in
// the supervisor half are never part of this walk.
#[derive(Clone, Copy)]
pub(super) struct Table<'a> {
    pub(super) page: &'a Page,
    pub(super) entries: Option<&'a core::sync::atomic::AtomicU16>,
    pub(super) shift: u32,
}

impl<'a> Table<'a> {
    pub(super) fn root(pin: &'a Pin) -> Self {
        Self {
            page: &pin.page,
            entries: None,
            shift: 39,
        }
    }
    #[inline]
    pub(super) fn slot(self, va: u64) -> &'a AtomicU64 {
        let index = ((va >> self.shift) & 511) as usize;
        // SAFETY: one pinned, aligned 4 KiB page, 512 hardware entries.
        unsafe { &*self.page.pointer().cast::<AtomicU64>().add(index) }
    }
    #[inline]
    fn child(self, pa: u64) -> Self {
        let shift = self.shift - 9;
        // SAFETY: follows a protected parent PTE or an invalidated entry
        // still owned by this same writer, prior to transferring its link.
        let child = unsafe { Link::child(self.page, pa, shift) };
        Self {
            page: &child.page,
            entries: Some(&child.entries),
            shift,
        }
    }
    pub(super) fn block(self, va: u64) -> bool {
        self.shift == 21 && arch::is_block(self.slot(va).load(Relaxed))
    }
    #[inline]
    pub(super) fn walk(mut self, va: u64) -> Self {
        assert!(va < arch::USER_END);
        while self.shift > 12 {
            let word = self.slot(va).load(Relaxed);
            if word == 0 || (self.shift == 21 && arch::is_block(word)) {
                break;
            }
            self = self.child(arch::descriptor_pa(word, self.shift));
        }
        self
    }
    // The table writer serializes all count changes. Hardware never
    // changes occupancy. The root always remains, even when empty.
    pub(super) fn increment(self) {
        if let Some(count) = self.entries {
            let used = count.load(Relaxed);
            debug_assert!(used < 512);
            count.store(used + 1, Relaxed);
        }
    }
    pub(super) fn decrement(self) {
        if let Some(count) = self.entries {
            let used = count.load(Relaxed);
            debug_assert!(used > 0);
            count.store(used - 1, Relaxed);
        }
    }

    // Walk the union without allocating, expanding across holes, or
    // visiting a shared ancestor twice for overlapping mremap endpoints.
    // Passes are separate so the TLB barrier precedes ALL retirements.
    fn visit(self, base: u64, ranges: &[Range<u64>], mut visit: impl FnMut(u64, &'a AtomicU64)) {
        let span = 1u64 << self.shift;
        let limit = (base + 512 * span).min(arch::USER_END);
        for (i, range) in ranges.iter().enumerate() {
            let lo = range.start.max(base);
            let hi = range.end.min(limit);
            if lo >= hi {
                continue;
            }
            for key in (lo >> self.shift)..=((hi - 1) >> self.shift) {
                let va = key << self.shift;
                if ranges[..i]
                    .iter()
                    .any(|r| !r.is_empty() && r.start < va + span && va < r.end)
                {
                    continue;
                }
                visit(va, self.slot(va));
            }
        }
    }
    // Both ISAs ignore the remaining bits when bit zero is clear. Leave
    // a reversible *invalid* marker until the writer completes the barrier.
    // No user PFN is left as the address of a non-present translation.
    pub(super) fn clear(
        self,
        base: u64,
        ranges: &[Range<u64>],
        changed: &mut bool,
        writes: Option<&trames_memory::HardwareWrites>,
    ) -> bool {
        let mut retire = writes
            .filter(|_| self.shift == 12)
            .map(|writes| writes.retirements());
        self.visit(base, ranges, |va, slot| {
            let word = slot.load(Relaxed);
            if word == 0 {
                return;
            }
            let pa = arch::descriptor_pa(word, self.shift);
            // Even a single-page revocation breaks the whole block. The
            // mm still owns unaffected subpages and refaults them normally.
            let block = self.shift == 21 && arch::is_block(word);
            if self.shift == 12 || block || self.child(pa).clear(va, ranges, changed, writes) {
                let marker = (!pa & !4095) | if block { 4 } else { 2 };
                if let Some(dirty) = retire.as_mut() {
                    let old = slot.swap(marker, Relaxed);
                    if arch::removed_dirty(old) == Some(true) {
                        dirty(va);
                    }
                } else {
                    slot.store(marker, Relaxed);
                }
                self.decrement();
                *changed = true;
            }
        });
        self.entries.is_some_and(|n| n.load(Relaxed) == 0)
    }
    pub(super) fn prune(
        self,
        base: u64,
        ranges: &[Range<u64>],
        pin: &Arc<Pin>,
        held: &mut Option<&mut Vec<Retired>>,
    ) {
        self.visit(base, ranges, |va, slot| {
            let word = slot.load(Relaxed);
            if word == 0 {
                return;
            }
            if word & 1 != 0 {
                // A partially affected parent retained other children.
                debug_assert!(self.shift > 12);
                self.child(arch::descriptor_pa(word, self.shift))
                    .prune(va, ranges, pin, held);
                return;
            }
            let pa = !word & !4095;
            slot.store(0, Relaxed);
            if self.shift == 12 || word & 4 != 0 {
                let leaf = LeafPin(pa);
                if let Some(pins) = held {
                    pins.push(Retired::Data { _pin: leaf });
                }
            } else {
                self.child(pa).prune(va, ranges, pin, held);
                let shift = self.shift - 9;
                // SAFETY: the parent was broken before the barrier, and
                // all child pins have been transferred or released.
                let page = unsafe { Link::detached(pa, shift) };
                if let Some(pins) = held {
                    pins.push(Retired::Branch {
                        pin: pin.clone(),
                        page: Some(page),
                        shift,
                    });
                } else {
                    pin.retire(page, shift);
                }
            }
        });
    }
}
