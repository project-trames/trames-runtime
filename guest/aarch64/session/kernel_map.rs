// SPDX-License-Identifier: GPL-3.0-or-later
//! Global supervisor-only normal memory, inner shareable, PXN and UXN.
use core::arch::asm;
pub(crate) const LEAF: u64 = 0x703 | (1 << 53) | (1 << 54);
pub(crate) fn publish() {
    // SAFETY: complete table stores before a following translation.
    unsafe { asm!("dsb ishst", "isb", options(nostack, preserves_flags)) }
}
pub(crate) fn invalidate(start: usize, end: usize) -> u64 {
    // SAFETY: invalid descriptors have already replaced this entire run.
    // Broadcast to all ASIDs, including CPUs still running other tasks.
    unsafe {
        asm!("dsb ishst", options(nostack, preserves_flags));
        for va in (start..end).step_by(4096) {
            let operand = (va >> 12) & ((1usize << 44) - 1);
            asm!("tlbi vaae1is, {}", in(reg) operand, options(nostack, preserves_flags));
        }
        asm!("dsb ish", "isb", options(nostack, preserves_flags));
    }
    0
}
pub(crate) fn reusable() -> u64 {
    0
}
