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
const FRAME: u64 = ((1 << 36) - 1) & !(PAGE_SIZE - 1);
const USER: u64 = 64;
const RO: u64 = 128;
const SLOTS: usize = COUNT / FRAMES;
static POOL: Extents<SLOTS> = Extents::new();
mod console;
pub mod entropy;
mod extent;
pub use console::{eof, input, send, write, writev};
pub(crate) use console::{pinned_stream, stream, stream_capacity};
pub(super) use extent::{expire, recall};
struct Space {
    loans: extent::Loans,
    input: core::ops::Range<usize>,
    mapped: [bool; COUNT],
    rights: [Permissions; COUNT],
    frame: [u64; COUNT],
}
mod address;
pub(crate) use address::STREAMS;
mod demand;
pub(crate) use address::{
    archive_window, bind_image, footprint, get_auxv, has_cold, has_shared_writer, name_area,
    page_table_kb, peak, prepare_stack, save_auxv, shared_word, thp, usage, FileFrame, Maps,
    ADDRESS_BYTES, AUX_BYTES, DEFAULT_THREADS, STACK_TOP,
};
pub(crate) fn cold_buffer(at: u64, len: usize, write: bool) -> Option<FileFrame> {
    let access = if write { Access::Write } else { Access::Read };
    address::missing(at, len as u64, access).map(|(_, source)| source)
}
pub(crate) use address::{
    audit_frames, changed, membarrier, release_files, reserve_space, retire_files, space_identity,
    stack_room, DescriptorPages, Mapping, PinBuilder, PinnedPages, RingPages, Source, StagedPage,
};
pub(crate) use demand::{finish_fault, prepare, prepare_input, user_fault};

pub use address::{activate, bank, fork, install, mdwe, owner_id, replace, STACK_SIZE};
fn owner() -> &'static SpinLock<Space> {
    &SPACE
}

const EMPTY: Space = Space {
    loans: extent::Loans::EMPTY,
    input: 0..0,
    mapped: [false; COUNT],
    rights: [Permissions::NONE; COUNT],
    frame: [0; COUNT],
};
static SPACE: SpinLock<Space> = SpinLock::new(EMPTY);

pub fn init() {
    if super::exec::enabled() {
        address::init()
    } else {
        // Only the static profile uses the 4 MiB supervisor alias.
        extent::init()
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
    if address::contains(va) {
        return address::entry(va);
    }
    assert!(va < END);
    if va < BASE && super::exec::enabled() {
        return address::low_entry(va);
    }
    let table = if va < BASE { 0x4000 } else { 0x7000 };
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
    publish_at(va, next, leaf(va));
}

fn publish_at(va: u64, next: u64, slot: *mut u64) {
    // SAFETY: EL1 owns the pinned leaf table. Break before make, and
    // complete the invalidation before the old frame can be reused.
    unsafe {
        let old = slot.read_volatile();
        if old == next {
            return;
        }
        if next != 0 && next & UXN == 0 && next & FRAME != ZERO {
            clean_code(next & FRAME);
            sync_code();
        }
        if old & 1 != 0 {
            slot.write_volatile(0);
            if super::exec::enabled() {
                address::invalidate(owner_id(), va);
            } else {
                asm!("dsb ishst", "tlbi vaae1is, {}", "dsb ish", "isb",
                    in(reg) va >> 12, options(nostack));
            }
        }
        // Invalid sparse PROT_NONE leaves can still own a physical
        // frame. Unmapping them must clear the software state as well.
        if next == 0 && old & 1 == 0 {
            slot.write_volatile(0);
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
            let Some(index) = POOL.take() else {
                return false;
            };
            let off = index as u64 * PAGE_SIZE;
            let (frame, alias) = (BASE + off, END + off);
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

pub fn init_program(base: u64) {
    sync_code();
    // SAFETY: read-only byte count for the fixed boot input window.
    let size = unsafe { (0x11f090 as *const usize).read() };
    if size > 65536 {
        super::finish(0xe019);
    }
    address::init_heap(base);
    smp::lock(owner()).input = 0..size;
}
pub fn brk(address: u64) -> Result<u64, u32> {
    if !crate::exec::enabled() {
        return Err(38);
    }
    address::brk(address)
}
pub fn mapping(number: u32, args: [u64; 6]) -> Result<u64, u32> {
    if crate::exec::enabled() {
        return address::mapping(number, args);
    }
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

fn fault_access(esr: u64) -> Access {
    if esr >> 26 == 0x20 {
        Access::Execute
    } else if esr & 64 != 0 {
        Access::Write
    } else {
        Access::Read
    }
}
pub fn fault_signal(va: u64, esr: u64) -> (u32, i32) {
    address::fault_signal(va, fault_access(esr))
}
// The first access to a sparse file can miss any table level and the data
// page. Keep translation admission and provider waits on the same ESR set.
fn resolvable(esr: u64) -> bool {
    matches!(esr & 63, 7 | 15) || (matches!(esr & 63, 4..=6) && crate::exec::enabled())
}
pub fn fault(va: u64, esr: u64, major: bool) -> bool {
    let access = fault_access(esr);
    if !resolvable(esr) {
        return false;
    }
    if crate::exec::enabled() {
        return address::contains(va) && address::resolve(va, access, major);
    }
    let Some(i) = window::start(va, 1) else {
        return false;
    };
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
    if crate::exec::enabled() && address::contains(at) {
        return address::admit(at, access).then_some(space);
    }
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

/// Returns the byte count before NUL, or the full capacity if truncated.
/// Never touch the page after a terminator.
pub fn read_string(at: u64, out: &mut [u8]) -> Result<usize, u32> {
    let mut done = 0;
    while done < out.len() {
        let addr = at.checked_add(done as u64).ok_or(14u32)?;
        let n = 128.min(out.len() - done).min(4096 - (addr as usize & 4095));
        read(addr, &mut out[done..done + n])?;
        if let Some(end) = out[done..done + n].iter().position(|&b| b == 0) {
            return Ok(done + end);
        }
        done += n;
    }
    Ok(done)
}

pub fn check_read(va: u64, len: usize) -> Result<(), u32> {
    transfer(va, len, Access::Read, |_, _, _| {})
}

pub fn check_store(va: u64, len: usize) -> Result<(), u32> {
    transfer(va, len, Access::Write, |_, _, _| {})
}

pub fn store(va: u64, bytes: &[u8]) -> Result<(), u32> {
    transfer(va, bytes.len(), Access::Write, |at, done, n| {
        // SAFETY: transfer pins the destination and bounds the source.
        unsafe { copy(at, bytes[done..].as_ptr() as usize, n) }
    })
}

// Resolve zero-page promotion before taking a wait bucket.
fn word(space: &mut Space, va: u64, write: bool) -> Option<*mut u32> {
    if va & 3 == 0 && crate::exec::enabled() && address::contains(va) {
        let access = if write { Access::Write } else { Access::Read };
        return address::admit(va, access).then_some(va as *mut u32);
    }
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

pub fn compare_exchange(va: u64, expected: u32, next: u32) -> Result<u32, u32> {
    use core::sync::atomic::{AtomicU32, Ordering::Relaxed};
    let mut space = smp::lock(owner());
    let p = word(&mut space, va, true).ok_or(14u32)?;
    // SAFETY: aligned writable word pinned until the exchange completes.
    let word = unsafe { AtomicU32::from_ptr(p) };
    Ok(word
        .compare_exchange(expected, next, Relaxed, Relaxed)
        .unwrap_or_else(|v| v))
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
                asm!("dsb ish", "str w0, [x1]", in("w0") 3u32, in("x1") crate::ENDPOINT + 0x08, options(nostack))
            }
            super::super::irq::check_deferred();
            PHASE.store(2, Release);
        }
        guard
    }
}
