// SPDX-License-Identifier: GPL-3.0-or-later
//! Grow the physical pool only after a write exhausts resident frames.
//! A returning slot stays reserved through stage-1 and stage-2 retirement.
use super::*;
use core::sync::atomic::{
    AtomicU64,
    Ordering::{Acquire, Release},
};

pub(super) struct Loans {
    pub(super) released: u64,
    returning: u64,
    target: u32,
    serial: u64,
    due: u64,
    growing: bool,
    waiting: bool,
}

impl Loans {
    pub const EMPTY: Self = Self {
        released: 0,
        returning: 0,
        target: 0,
        serial: 0,
        due: 0,
        growing: false,
        waiting: false,
    };
}

fn elastic() -> bool {
    // SAFETY: immutable EL1 boot capability.
    unsafe { (0x11f020 as *const u64).read() == 1 }
}

pub(super) fn init() {
    // SAFETY: boot alone initializes the empty directory entry before
    // any task uses the direct map. Keep one block for the fixed pool.
    let dynamic = elastic();
    let entry = if dynamic {
        0xb003
    } else {
        BASE | PXN | UXN | 0x701
    };
    unsafe {
        (0x3010 as *mut u64).write_volatile(entry);
        asm!("dsb ishst", "isb", options(nostack));
    }
    if dynamic {
        assert!(irq::pair());
        // SAFETY: supervisor-only startup policy, excluding slot 0.
        let keep = unsafe { (0x11f028 as *const u64).read() };
        assert!(keep < SLOTS as u64);
        smp::lock(&SPACE).loans.target = keep as u32;
        install(0);
    } else {
        for slot in 0..SLOTS {
            POOL.publish(slot);
        }
    }
}

fn alias(i: usize) -> *mut u64 {
    (0xb000 + i * 8) as *mut u64
}

fn install(slot: usize) {
    // SAFETY: only the owner of a confirmed grant writes its EL1 aliases.
    unsafe {
        for i in slot * FRAMES..(slot + 1) * FRAMES {
            let frame = BASE + i as u64 * PAGE_SIZE;
            alias(i).write_volatile(frame | PXN | UXN | 0x703);
        }
        asm!("dsb ishst", "isb", options(nostack));
    }
    POOL.publish(slot);
}

fn exchange(slot: usize, grow: bool) -> bool {
    assert!(slot > 0 && slot < SLOTS && !smp::pin().disabled());
    // SAFETY: per-vCPU pinned mailbox. The host writes the matching
    // completion before resuming the requesting CPU. Zero means denied.
    unsafe {
        let reply = (0xa100 + smp::cpu() * 512) as *mut u32;
        let seq = reply.add(1).read().checked_add(1).unwrap();
        assert!(seq < 1 << 28);
        reply.add(1).write(seq);
        let request = seq << 4 | (slot as u32) << 1 | u32::from(grow);
        asm!("dsb sy", "str w0, [x1]", in("w0") request, in("x1") crate::ENDPOINT + 0x10, options(nostack));
        reply.read_volatile() == request
    }
}

// With two CPUs only the peer can be waiting for this transition.
fn complete(mut space: Guard<'static, Space>) {
    let wake = core::mem::take(&mut space.loans.waiting);
    drop(space);
    if wake {
        irq::notify();
    }
}

pub(super) fn prepare(
    mut space: Guard<'static, Space>,
    i: usize,
    access: Access,
) -> Option<Guard<'static, Space>> {
    // Always recheck the current mapping after dropping SPACE, even if
    // we initiated the grant. A peer may have retired or filled the page.
    while bank() == 0
        && access == Access::Write
        && space.frame[i] < BASE
        && space.rights[i].write
        && space.rights[i].read
        && !POOL.available()
    {
        if !elastic() {
            return None;
        }
        let slot = (POOL.live() | space.loans.returning).trailing_ones() as usize;
        if space.loans.growing || slot == SLOTS {
            assert!(space.loans.growing || space.loans.returning != 0);
            space.loans.waiting = true;
            drop(space);
            // No runnable peer on this CPU can finish the other CPU's
            // synchronous provider call. An early SGI also wakes WFI.
            irq::wait_for_memory();
        } else {
            space.loans.growing = true;
            drop(space);
            let granted = exchange(slot, true);
            space = smp::lock(&SPACE);
            space.loans.growing = false;
            if granted {
                let spare = POOL.available();
                install(slot);
                // The triggering mapping may have disappeared while
                // the host granted this range. Return an unused grant.
                if spare
                    || space.frame[i] >= BASE
                    || !space.rights[i].read
                    || !space.rights[i].write
                {
                    space.loans.released |= 1 << slot;
                    reclaim(space, true);
                    space = smp::lock(&SPACE);
                    continue;
                }
            }
            if !space.loans.waiting && granted {
                continue;
            }
            complete(space);
            if !granted {
                return None;
            }
        }
        space = smp::lock(&SPACE);
    }
    Some(space)
}

// The command and each result are aligned, single-copy atomic words.
// Results count a withdrawn range as live until stage 2 acknowledges it.
fn mailbox(i: usize) -> &'static AtomicU64 {
    // SAFETY: a dedicated resident EL1 record, shared with the provider.
    unsafe { AtomicU64::from_ptr((0xa400 + i * 8) as *mut u64) }
}

impl Loans {
    fn report(&mut self) {
        if self.serial == 0 {
            return;
        }
        let live = (POOL.live() | self.returning) & !1;
        let sample =
            self.serial | self.returning << 24 | live << 16 | u64::from(POOL.occupied_in(!1));
        if self.due != 0 {
            if live.count_ones() <= self.target {
                self.due = 0;
            } else if irq::ticks() >= self.due {
                // Preserve the missed target after subsequent recovery.
                mailbox(2).store(sample, Release);
                self.due = 0;
            }
        }
        mailbox(1).store(sample, Release);
    }
}

#[inline(never)]
pub(crate) fn recall(user: bool) {
    let word = mailbox(0).load(Acquire);
    let serial = word & !0xffff_ffff;
    let target = word as u8 as u32;
    let mut space = smp::lock(&SPACE);
    let state = &mut space.loans;
    // Duplicate and out-of-order commands cannot move a deadline.
    if serial > state.serial && target < SLOTS as u32 {
        state.report();
        state.serial = serial;
        state.target = target;
        let us = word >> 8 & 0xff_ffff;
        state.due = irq::ticks()
            .saturating_add((irq::hz() * us).div_ceil(1_000_000))
            .max(1);
        state.report();
        state.released = POOL.live() & !1;
        reclaim(space, false);
        space = smp::lock(&SPACE);
        let due = space.loans.due;
        drop(space);
        if due != 0 {
            mailbox(4).store(irq::rotations(), Release);
        }
        irq::memory_deadline(due);
    } else {
        drop(space);
    }
    // One writer, the configured SPI target. High word counts deliveries.
    let n = (mailbox(3).load(Acquire) >> 32) + 1;
    mailbox(3).store(
        n << 32 | (smp::cpu() as u64) << 8 | u64::from(user),
        Release,
    );
}

#[inline(never)]
pub(crate) fn expire() {
    let before = mailbox(4).load(Acquire);
    mailbox(4).store(irq::rotations() - before, Release);
    smp::lock(&SPACE).loans.report();
}

pub(super) fn trim(space: Guard<'static, Space>) {
    reclaim(space, false);
}

fn reclaim(mut space: Guard<'static, Space>, unused_grant: bool) {
    // Ordinary edits nominate only the slots that lost a mapping.
    // A new provider target also examines previously retained slots.
    let mut candidates = core::mem::take(&mut space.loans.released) & !1;
    if candidates == 0 || !elastic() {
        return;
    }
    while candidates != 0 {
        if !unused_grant && POOL.live().count_ones() <= space.loans.target + 1 {
            break;
        }
        // Match the allocator's low-first packing by trimming high slots first.
        let slot = candidates.ilog2() as usize;
        candidates &= !(1 << slot);
        if !POOL.withdraw(slot) {
            continue;
        }
        space.loans.returning |= 1 << slot;
        drop(space);
        // SAFETY: all user translations were retired before frame
        // release. Close the EL1 aliases on both CPUs before unmapping.
        unsafe {
            for i in slot * FRAMES..(slot + 1) * FRAMES {
                alias(i).write_volatile(0);
            }
            asm!("dsb ishst", options(nostack));
            for i in slot * FRAMES..(slot + 1) * FRAMES {
                asm!("tlbi vaae1is, {}", in(reg) END / PAGE_SIZE + i as u64, options(nostack));
            }
            asm!("dsb ish", "isb", options(nostack));
        }
        assert!(exchange(slot, false));
        space = smp::lock(&SPACE);
        // Observe a deadline crossed during an external operation
        // before removing the last outstanding range from the sample.
        space.loans.report();
        space.loans.returning &= !(1 << slot);
        space.loans.report();
        if space.loans.waiting {
            complete(space);
            if candidates == 0 {
                return;
            }
            space = smp::lock(&SPACE);
        }
    }
    space.loans.report();
}
