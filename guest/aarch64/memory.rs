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
const FRAME: u64 = 0x1fff000;
const USER: u64 = 64;
const RO: u64 = 128;
const SLOTS: usize = COUNT / FRAMES;
static POOL: Extents<SLOTS> = Extents::new();
mod console;
mod extent;
pub use console::{input, poll, send, write, writev};
pub(super) use extent::{expire, recall};
struct Space {
    loans: extent::Loans,
    heap: u64,
    current: u64,
    input: core::ops::Range<usize>,
    mapped: [bool; COUNT],
    rights: [Permissions; COUNT],
    frame: [u64; COUNT],
}
mod address;
pub use address::{activate, bank, fork, replace, BANKS};
use address::{fresh, owner, table};

const EMPTY: Space = Space {
    loans: extent::Loans::EMPTY,
    heap: 0,
    current: 0,
    input: 0..0,
    mapped: [false; COUNT],
    rights: [Permissions::NONE; COUNT],
    frame: [0; COUNT],
};
static SPACE: SpinLock<Space> = SpinLock::new(EMPTY);

pub fn init() {
    extent::init();
    if super::exec::enabled() {
        address::init()
    }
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
    let table = if va < BASE { 0x4000 } else { table(bank()) };
    (table + ((va >> 12) & 511) * 8) as *mut u64
}

fn clean_code(frame: u64) {
    let base = if (BASE..END).contains(&frame) {
        END + frame - BASE
    } else {
        frame
    };
    let ctr: u64;
    // SAFETY: the frame is pinned through its supervisor alias.
    // CTR_EL0.IDC means the barrier in sync_code suffices for D-cache.
    unsafe {
        asm!("mrs {}, ctr_el0", out(reg) ctr, options(nostack));
        if ctr & (1 << 28) == 0 {
            for a in (base..base + PAGE_SIZE).step_by(4 << ((ctr >> 16) & 15)) {
                asm!("dc cvau, {}", in(reg) a, options(nostack));
            }
        }
    }
}

pub fn sync_code() {
    // SAFETY: complete all cleans and invalidate instruction aliases
    // before any CPU can execute newly installed code.
    unsafe { asm!("dsb ish", "ic ialluis", "dsb ish", "isb", options(nostack)) }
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
            clean_code(next & FRAME);
            sync_code();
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
        if (BASE..END).contains(&old) && old != frame {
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
            let Some((frame, alias)) = fresh(i) else {
                return false;
            };
            // SAFETY: private, unpublished frame in the EL1-only direct map.
            unsafe { (alias as *mut u8).write_bytes(0, PAGE_SIZE as usize) }
            frame
        } else {
            ZERO
        };
        self.update(i, p, frame);
        true
    }
}

// Boot owns the fixed pool. Fill the frame through its private alias
// before publishing the final rights, including for executable pages.
pub fn install(va: u64, rights: Permissions, bytes: &[u8]) {
    assert!(va.is_multiple_of(PAGE_SIZE) && bytes.len() <= PAGE_SIZE as usize);
    let i = window::start(va, PAGE_SIZE).unwrap();
    let (frame, alias) = fresh(i).unwrap();
    // SAFETY: the reserved frame cannot alias the input or be accessed
    // by a task before init_program completes.
    unsafe {
        let dst = alias as *mut u8;
        core::ptr::copy_nonoverlapping(bytes.as_ptr(), dst, bytes.len());
        dst.add(bytes.len())
            .write_bytes(0, PAGE_SIZE as usize - bytes.len());
    }
    if rights.execute {
        clean_code(frame);
    }
    let mut space = smp::lock(owner());
    assert!(!space.mapped[i]);
    space.mapped[i] = true;
    space.frame[i] = frame;
    space.rights[i] = rights;
    // SAFETY: the launch window is initially empty, no EL0 has run
    // and there is no peer. Publish all fresh leaves in one batch.
    unsafe {
        assert_eq!(leaf(va).read_volatile(), 0);
        leaf(va).write_volatile(user_page(frame, rights));
    }
}

pub fn init_program(base: u64) {
    sync_code();
    // SAFETY: read-only byte count for the fixed boot input window.
    let size = unsafe { (0x11f090 as *const usize).read() };
    if size > 65536 {
        super::finish(0xe019);
    }
    let mut space = smp::lock(owner());
    space.heap = base;
    space.current = base;
    space.input = 0..size;
}

pub fn brk(address: u64) -> Result<u64, u32> {
    let mut space = smp::lock(owner());
    if space.heap == 0 {
        return Err(38);
    }
    if !(space.heap..=END).contains(&address) {
        return Ok(space.current);
    }
    let index = |at: u64| (at - BASE).div_ceil(PAGE_SIZE) as usize;
    let old = index(space.current);
    let new = index(address);
    if new > old && space.mapped[old..new].contains(&true) {
        return Ok(space.current);
    }
    for i in old..new {
        space.mapped[i] = true;
        space.update(i, Permissions::RW, 0);
    }
    for i in new..old {
        space.mapped[i] = false;
        space.update(i, Permissions::NONE, 0);
    }
    space.current = address;
    extent::trim(space);
    Ok(address)
}

pub fn mapping(number: u32, args: [u64; 6]) -> Result<u64, u32> {
    let mut space = smp::lock(owner());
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
    let space = smp::lock(owner());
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

fn pin_page(
    mut space: Guard<'static, Space>,
    at: u64,
    access: Access,
) -> Option<Guard<'static, Space>> {
    if at >= END {
        return None;
    }
    if let Some(i) = window::start(at, 1) {
        space = extent::prepare(space, i, access)?;
        if !space.admit(i, access) {
            return None;
        }
    }
    accessible(at, access == Access::Write).then_some(space)
}

fn transfer(
    va: u64,
    len: usize,
    access: Access,
    mut part: impl FnMut(usize, usize, usize),
) -> Result<(), u32> {
    let mut done = 0;
    while done < len {
        let at = va.checked_add(done as u64).ok_or(14u32)?;
        let _space = pin_page(smp::lock(owner()), at, access).ok_or(14u32)?;
        let n = (len - done).min(4096 - (at as usize & 4095));
        part(at as usize, done, n);
        done += n;
    }
    Ok(())
}

pub fn read(va: u64, bytes: &mut [u8]) -> Result<(), u32> {
    transfer(va, bytes.len(), Access::Read, |at, done, n| {
        // SAFETY: transfer pins the source and bounds the destination.
        unsafe { copy(bytes[done..].as_mut_ptr() as usize, at, n) }
    })
}

pub fn store(va: u64, bytes: &[u8]) -> Result<(), u32> {
    transfer(va, bytes.len(), Access::Write, |at, done, n| {
        // SAFETY: transfer pins the destination and bounds the source.
        unsafe { copy(at, bytes[done..].as_ptr() as usize, n) }
    })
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
    let mut space = smp::lock(owner());
    let p = word(&mut space, va, false).ok_or(14u32)?;
    f(p)
}

pub fn store_tid(va: u64, tid: u32) -> bool {
    let mut space = smp::lock(owner());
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
            if let Some(g) = owner().try_lock(pin, 12) {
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
