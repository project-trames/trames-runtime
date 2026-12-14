// SPDX-License-Identifier: GPL-3.0-or-later
//! The address space owns stage-1 edits. Resident user copies pin the
//! translation until the final load/store. Only explicit futex operations
//! need the wait bucket as well.
use super::window::{self, BASE, COUNT, END};
use super::{irq, smp};
use core::arch::asm;
use trames_execution::{
    elf::PAGE_SIZE,
    memory::{
        extent::{Extents, FRAMES},
        mapping::AnonymousEdit,
        Access, Permissions,
    },
    Aarch64Abi,
};
use trames_kernel::sync::guest::{Guard, SpinLock};

const PXN: u64 = 1 << 53;
const UXN: u64 = 1 << 54;
const ZERO: u64 = 0x8000;
const FRAME: u64 = 0x3ff000;
const USER: u64 = 64;
const RO: u64 = 128;
const SLOTS: usize = COUNT / FRAMES;
static POOL: Extents<SLOTS> = Extents::new();
mod extent;
pub(super) use extent::{expire, recall};
struct Space {
    loans: extent::Loans,
    mapped: [bool; COUNT],
    rights: [Permissions; COUNT],
    frame: [u64; COUNT],
}
static SPACE: SpinLock<Space> = SpinLock::new(Space {
    loans: extent::Loans::EMPTY,
    mapped: [false; COUNT],
    rights: [Permissions::NONE; COUNT],
    frame: [0; COUNT],
});

pub fn init() {
    extent::init();
}

pub fn user_page(frame: u64, p: Permissions) -> u64 {
    if frame == 0 || !p.read {
        return 0;
    }
    frame
        | 0x703
        | USER
        | PXN
        | if p.write && frame != ZERO { 0 } else { RO }
        | if p.execute { 0 } else { UXN }
}

fn leaf(va: u64) -> *mut u64 {
    assert!(va < END);
    let table = if va < BASE { 0x4000 } else { 0x7000 };
    (table + ((va >> 12) & 511) * 8) as *mut u64
}

pub fn publish(va: u64, next: u64) {
    let slot = leaf(va);
    // SAFETY: EL1 owns the pinned leaf table. Break before make, and
    // complete the invalidation before the old frame can be reused.
    unsafe {
        let old = slot.read_volatile();
        if old == next {
            return;
        }
        if next != 0 && next & UXN == 0 {
            // Publish newly copied code through the kernel alias.
            let frame = next & FRAME;
            let base = if frame >= BASE {
                END + frame - BASE
            } else {
                frame
            };
            let ctr: u64;
            asm!("mrs {}, ctr_el0", out(reg) ctr, options(nostack));
            for a in (base..base + PAGE_SIZE).step_by(4 << ((ctr >> 16) & 15)) {
                asm!("dc cvau, {}", in(reg) a, options(nostack));
            }
            asm!("dsb ish", "ic ialluis", "dsb ish", "isb", options(nostack));
        }
        if old & 1 != 0 {
            slot.write_volatile(0);
            asm!("dsb ishst", "tlbi vaae1is, {}", "dsb ish", "isb",
                in(reg) va >> 12, options(nostack));
        }
        if next != 0 {
            slot.write_volatile(next);
            asm!("dsb ishst", "isb", options(nostack));
        }
    }
}

impl Space {
    fn update(&mut self, i: usize, p: Permissions, frame: u64) {
        let old = self.frame[i];
        publish(BASE + i as u64 * PAGE_SIZE, user_page(frame, p));
        self.frame[i] = frame;
        self.rights[i] = p;
        if old >= BASE && old != frame {
            let index = ((old - BASE) / PAGE_SIZE) as usize;
            POOL.release(index);
            self.loans.released |= 1 << (index / FRAMES);
        }
    }

    fn admit(&mut self, i: usize, access: Access) -> bool {
        let p = self.rights[i];
        if !p.allows(access) || !p.read {
            return false;
        }
        let old = self.frame[i];
        if old >= BASE || (old == ZERO && access != Access::Write) {
            return true;
        }
        let frame = if access == Access::Write {
            let Some(index) = POOL.take() else {
                return false;
            };
            let offset = index as u64 * PAGE_SIZE;
            // SAFETY: private, unpublished frame in the EL1-only direct map.
            unsafe { ((END + offset) as *mut u8).write_bytes(0, PAGE_SIZE as usize) }
            BASE + offset
        } else {
            ZERO
        };
        self.update(i, p, frame);
        true
    }
}

pub fn mapping(number: u32, args: [u64; 6]) -> Result<u64, u32> {
    let mut space = smp::lock(&SPACE);
    if number == 222 {
        let (range, p) = window::place::<Aarch64Abi>(&space.mapped, args)?;
        let first = range.start;
        for i in range {
            space.update(i, p, 0);
            space.mapped[i] = true;
        }
        extent::trim(space);
        return Ok(BASE + first as u64 * PAGE_SIZE);
    }
    if let Some((range, edit)) = window::edit::<Aarch64Abi>(&space.mapped, number, args)? {
        for i in range {
            let (p, frame) = match edit {
                AnonymousEdit::Unmap => {
                    space.mapped[i] = false;
                    (Permissions::NONE, 0)
                }
                AnonymousEdit::Protect(p) => (p, space.frame[i]),
                AnonymousEdit::Discard => (space.rights[i], 0),
            };
            space.update(i, p, frame);
        }
        extent::trim(space);
    }
    Ok(0)
}

pub fn fault(va: u64, esr: u64) -> bool {
    let Some(i) = window::start(va, 1) else {
        return false;
    };
    let access = if esr >> 26 == 0x20 {
        Access::Execute
    } else if esr & 64 != 0 {
        Access::Write
    } else {
        Access::Read
    };
    if !matches!(esr & 63, 7 | 15) {
        return false;
    }
    #[cfg(not(pause_probe))]
    let space = smp::lock(&SPACE);
    #[cfg(pause_probe)]
    let space = probe::acquire(i, access);
    // Another vCPU may have resolved the same fault (or replaced the
    // mapping) after the hardware walk. Retry only if still authorized.
    extent::prepare(space, i, access).is_some_and(|mut space| space.admit(i, access))
}

// SAFETY: both regions are accessible for n > 0 bytes and disjoint.
// Other CPUs can concurrently access EL0 bytes. Never form Rust
// references to them or assume that multiple loads are atomic.
unsafe fn copy(dst: usize, src: usize, n: usize) {
    unsafe {
        asm!("2:", "ldrb {byte:w}, [{src}], #1", "strb {byte:w}, [{dst}], #1",
             "subs {left}, {left}, #1", "b.ne 2b",
             byte = out(reg) _, src = inout(reg) src => _,
             dst = inout(reg) dst => _, left = inout(reg) n => _, options(nostack));
    }
}

fn transfer(va: u64, bytes: &mut [u8], access: Access) -> Result<(), u32> {
    let mut done = 0;
    while done < bytes.len() {
        let at = va
            .checked_add(done as u64)
            .filter(|&p| p < END)
            .ok_or(14u32)?;
        let mut space = smp::lock(&SPACE);
        if let Some(i) = window::start(at, 1) {
            space = extent::prepare(space, i, access).ok_or(14u32)?;
            if !space.admit(i, access) {
                return Err(14);
            }
        }
        if !accessible(at, access == Access::Write) {
            return Err(14);
        }
        let n = (bytes.len() - done).min(4096 - (at as usize & 4095));
        let kernel = bytes[done..].as_mut_ptr() as usize;
        // SAFETY: SPACE pins this page through the last access. The
        // supervisor buffer is disjoint from every EL0 mapping.
        unsafe {
            match access {
                Access::Read => copy(kernel, at as usize, n),
                Access::Write => copy(at as usize, kernel, n),
                Access::Execute => unreachable!(),
            }
        }
        done += n;
    }
    Ok(())
}

pub fn read(va: u64, bytes: &mut [u8]) -> Result<(), u32> {
    transfer(va, bytes, Access::Read)
}

pub fn store_time(va: u64, mut bytes: [u8; 16]) -> Result<(), u32> {
    transfer(va, &mut bytes, Access::Write)
}

// The console is a bounded output record shared with the test runner.
// Never borrow user memory beyond the page whose access was just admitted.
pub fn write(args: [u64; 6]) -> Result<u64, u32> {
    if !matches!(args[0], 1 | 2) {
        return Err(9);
    }
    let mut space = smp::lock(&SPACE);
    let console = 0x6000 as *mut u32;
    // SAFETY: SPACE serializes this EL1-only bounded output record.
    let used = unsafe { console.read() } as usize;
    let len = (args[2] as usize).min(4092 - used);
    let mut copied = 0;
    while copied < len {
        let va = args[1].checked_add(copied as u64).ok_or(14u32)?;
        if let Some(i) = window::start(va, 1) {
            space.admit(i, Access::Read);
        }
        if va >= END || !accessible(va, false) {
            if copied == 0 {
                return Err(14);
            }
            break;
        }
        let n = (len - copied).min(4096 - (va as usize & 4095));
        // SAFETY: the pinned source and bounded console do not overlap.
        unsafe { copy(0x6004 + used + copied, va as usize, n) }
        copied += n;
    }
    // SAFETY: count is bounded by the output page.
    unsafe {
        console.write((used + copied) as u32);
    }
    Ok(copied as u64)
}

// Resolve zero-page promotion before taking a wait bucket.
fn word(space: &mut Space, va: u64, write: bool) -> Option<*mut u32> {
    if va & 3 != 0 || va >= END {
        return None;
    }
    if let Some(i) = window::start(va, 4) {
        let access = if write { Access::Write } else { Access::Read };
        if !space.admit(i, access) {
            return None;
        }
    }
    accessible(va, write).then_some(va as *mut u32)
}

fn accessible(va: u64, write: bool) -> bool {
    // SAFETY: leaf is pinned and only EL1 mutates this translation.
    let pte = unsafe { leaf(va).read_volatile() };
    pte & (USER | 1) == USER | 1 && (!write || pte & RO == 0)
}

pub fn with_word<T>(va: u64, f: impl FnOnce(*mut u32) -> Result<T, u32>) -> Result<T, u32> {
    let mut space = smp::lock(&SPACE);
    let p = word(&mut space, va, false).ok_or(14u32)?;
    f(p)
}

pub fn store_tid(va: u64, tid: u32) -> bool {
    let mut space = smp::lock(&SPACE);
    if va & 3 == 0 {
        if let Some(i) = window::start(va, 4) {
            let Some(ready) = extent::prepare(space, i, Access::Write) else {
                return false;
            };
            space = ready;
        }
    }
    let Some(p) = word(&mut space, va, true) else {
        return false;
    };
    // SAFETY: pinned aligned writable word. A concurrent user load or
    // store observes ordinary architectural word semantics.
    unsafe {
        asm!("str {tid:w}, [{p}]", p=in(reg) p, tid=in(reg) tid, options(nostack,preserves_flags))
    }
    true
}

// Only the separate fault-injection build exits while holding a lock.
// In the parallel test both CPUs have just read the same zero page and
// must promote it. Detect a competing acquisition during the suspension.
#[cfg(pause_probe)]
mod probe {
    use super::*;
    use core::sync::atomic::{
        AtomicU32,
        Ordering::{Acquire, Release},
    };
    use trames_kernel::sync::guest::Guard;

    static PHASE: AtomicU32 = AtomicU32::new(0);

    fn ticks() -> u64 {
        let value;
        // SAFETY: EL1 has access to the virtual counter.
        unsafe { asm!("isb", "mrs {}, cntvct_el0", out(reg) value, options(nostack)) }
        value
    }

    pub fn acquire(i: usize, access: Access) -> Guard<'static, Space> {
        let pin = smp::pin();
        assert!(!pin.disabled());
        if access == Access::Write && PHASE.load(Acquire) == 0 {
            super::super::irq::competing();
        }
        let mut began = None;
        let guard = loop {
            if let Some(g) = SPACE.try_lock(pin, 12) {
                break g;
            }
            if began.is_none() && PHASE.load(Acquire) == 1 {
                began = Some(ticks());
            }
        };
        if let Some(start) = began {
            let elapsed = ticks() - start;
            let frequency: u64;
            // SAFETY: this CPU alone reports the observed wait after
            // acquiring the same lock. The peer reports the MMIO exit.
            unsafe {
                asm!("mrs {}, cntfrq_el0", out(reg) frequency, options(nostack));
                ((0xa0a0 + smp::cpu() * 512) as *mut [u64; 2]).write_volatile([elapsed, frequency]);
            }
        }
        if access == Access::Write && guard.frame[i] == ZERO && PHASE.load(Acquire) == 0 {
            assert!(pin.disabled());
            PHASE.store(1, Release);
            // SAFETY: test-only suspension without changing lock ownership.
            unsafe {
                asm!("dsb ish", "str w0, [x1]", in("w0") 3u32, in("x1") 0x600008u64, options(nostack))
            }
            super::super::irq::check_deferred();
            PHASE.store(2, Release);
        }
        guard
    }
}
