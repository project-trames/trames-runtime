// SPDX-License-Identifier: GPL-3.0-or-later
//! Grow the physical pool only after a write exhausts resident frames.
//! A returning slot stays reserved through stage-1 and stage-2 retirement.
use super::*;

pub(super) struct Loans {
    pub(super) released: u64,
    returning: u64,
    growing: bool,
    waiting: bool,
}

impl Loans {
    pub const EMPTY: Self = Self {
        released: 0,
        returning: 0,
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
        asm!("dsb sy", "str w0, [x1]", in("w0") request, in("x1") 0x600010u64, options(nostack));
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
    while access == Access::Write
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
                    trim(space);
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

pub(super) fn trim(mut space: Guard<'static, Space>) {
    // Only slots that lost a mapping in this edit could have emptied.
    // No other operation releases a published user frame.
    let mut candidates = core::mem::take(&mut space.loans.released) & !1;
    if candidates == 0 || !elastic() {
        return;
    }
    while candidates != 0 {
        let slot = candidates.trailing_zeros() as usize;
        candidates &= candidates - 1;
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
        space.loans.returning &= !(1 << slot);
        if space.loans.waiting {
            complete(space);
            if candidates == 0 {
                return;
            }
            space = smp::lock(&SPACE);
        }
    }
}
