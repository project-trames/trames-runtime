// SPDX-License-Identifier: GPL-3.0-or-later
//! Non-global supervisor PTEs, PCID disabled. Keep retired VA unavailable
//! until every running CPU has flushed after removal. Never wait for a
//! descheduled CPU: use other addresses in the shared window meanwhile.
use crate::session::{trames_guest_cpu, CPUS};
use core::{
    arch::asm,
    sync::atomic::{
        AtomicU64,
        Ordering::{Acquire, Release, SeqCst},
    },
};

pub(crate) const LEAF: u64 = 3 | (1 << 63);
static EPOCH: AtomicU64 = AtomicU64::new(0);
static SEEN: [AtomicU64; CPUS] = [const { AtomicU64::new(0) }; CPUS];

pub(crate) fn publish() {} // Normal WB mappings, ordered stores on amd64.

pub(crate) fn invalidate(_: usize, _: usize) -> u64 {
    // All old PTEs are invalid. The owner has relinquished all references.
    // Return physical frames immediately, but quarantine these VAs. The tag
    // uses only software bits in a nonpresent entry, never a present PFN.
    EPOCH.fetch_add(4, SeqCst) + 4
}

pub(super) fn switch(pa: u64) {
    let epoch = EPOCH.load(Acquire);
    // SAFETY: private CR3 with the shared supervisor branches. With PCID
    // off and G clear, this also revokes stale kernel aliases on this CPU.
    unsafe { asm!("mov cr3, {}", in(reg) pa, options(nostack)) }
    if epoch != 0 {
        SEEN[trames_guest_cpu()].store(epoch, Release);
    }
}

// A retained user CR3 also covers the shared supervisor half. A genuine
// alias withdrawal still needs acknowledgement before that VA is reusable.
pub(super) fn synchronize() {
    let seen = SEEN[trames_guest_cpu()].load(Acquire);
    if seen != EPOCH.load(Acquire) {
        refresh(seen);
        #[cfg(session_write_probe)]
        crate::session::local().translations.aliases.fetch_add(
            1, core::sync::atomic::Ordering::Relaxed,
        );
    }
}

fn refresh(previous: u64) {
    let epoch = EPOCH.load(SeqCst);
    if previous != epoch {
        // SAFETY: reload the live CR3 without changing its root or flags.
        unsafe { asm!("mov {0}, cr3", "mov cr3, {0}", out(reg) _, options(nostack)) }
    }
    SEEN[trames_guest_cpu()].store(epoch, SeqCst);
}

pub(crate) fn reusable() -> u64 {
    refresh(SEEN[trames_guest_cpu()].load(Acquire));
    SEEN.iter().map(|s| s.load(SeqCst)).min().unwrap()
}

// Called only for the interrupt-masked idle trampoline and terminal exit.
// No mapped heap memory may be accessed before resume. Announce active
// before sampling EPOCH so a concurrent scanner either sees this CPU or
// its retirement precedes our local flush.
pub(crate) fn park() -> u64 {
    SEEN[trames_guest_cpu()].swap(u64::MAX, SeqCst)
}
pub(crate) fn resume(previous: u64) {
    let cpu = trames_guest_cpu();
    SEEN[cpu].store(0, SeqCst);
    let epoch = EPOCH.load(SeqCst);
    if previous != epoch {
        // SAFETY: reload the live CR3 without changing its root or flags.
        unsafe { asm!("mov {0}, cr3", "mov cr3, {0}", out(reg) _, options(nostack)) }
    }
    if epoch != 0 {
        SEEN[cpu].store(epoch, SeqCst);
    }
}
