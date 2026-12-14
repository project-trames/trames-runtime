// SPDX-License-Identifier: GPL-3.0-or-later
pub use crate::boot::SP;
use core::arch::asm;
use trames_execution::X86_64Abi;
const NX: u64 = 1 << 63;

pub fn probe() -> bool {
    // SAFETY: the fixed boot record is immutable and supervisor-only.
    unsafe { (0x11f008 as *const u64).read() == 0 }
}

#[no_mangle]
extern "C" fn load_user() -> u64 {
    super::time::init();
    super::quantum::init();
    let entry = crate::boot::load::<X86_64Abi>(
        |va, p| va | 5 | if p.write { 2 } else { 0 } | if p.execute { 0 } else { NX },
        |addr, leaf| {
            // SAFETY: boot owns this leaf and no user task has started.
            unsafe {
                let slot = (0x4000 + addr / 4096 * 8) as *mut u64;
                slot.write_volatile(leaf);
                asm!("invlpg [{}]", in(reg) addr, options(nostack, preserves_flags));
            }
        },
    );
    super::anonymous::init();
    super::smp::exercise_translations();
    entry
}
