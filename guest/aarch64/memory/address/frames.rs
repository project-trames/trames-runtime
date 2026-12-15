// SPDX-License-Identifier: GPL-3.0-or-later
//! One physical pool for data, table pages and address-space records.
//! Only EL1 on the dynamic boot CPU changes ownership or references.
use super::*;
use core::num::NonZeroU32;

const PER_BANK: usize = ENTRIES + sparse::CAPACITY / PAGE_SIZE as usize;
const COUNT: usize = SEGMENTS * PER_BANK;
const STATE: u64 = sparse::GRANT + sparse::CONTROL;
// The first MiB is the allocator bitmap. The remaining three hold
// references, archive keys and long-term writable pin counts.
const REFS: u64 = sparse::CONTROL + (1 << 20);
const _: () = assert!(
    COUNT.is_multiple_of(64)
        && COUNT < u32::MAX as usize
        && size_of::<State>() <= (REFS - sparse::CONTROL) as usize
        && REFS as usize + PER_BANK * size_of::<FrameInfo>() <= sparse::DATA as usize
);

struct State {
    live: usize,
    cached: usize,
    shmem: usize,
    indices: usize,
    next: usize,
    reserved: usize,
    high: usize,
    used: [u64; COUNT / 64],
    pins: usize,
}

fn with<T>(f: impl FnOnce(&mut State) -> T) -> T {
    // SAFETY: the fresh grant is zeroed. No borrow crosses a callback
    // into the scheduler, mapping code or another allocator operation.
    unsafe { f(&mut *(STATE as *mut State)) }
}

pub(super) fn shmem_bytes() -> (usize, usize) {
    with(|s| (s.shmem * PAGE_SIZE as usize, s.indices * PAGE_SIZE as usize))
}

// One charge per object page, independent of fork and resident PTE pins.
pub(super) fn charge_shmem(index: bool, add: bool) {
    with(|s| {
        let count = if index { &mut s.indices } else { &mut s.shmem };
        if add {
            *count += 1;
        } else {
            *count -= 1;
        }
    });
}

pub(super) fn bytes() -> (usize, usize) {
    with(|s| (s.live * PAGE_SIZE as usize, s.cached * PAGE_SIZE as usize))
}

// Fill both data grants in a bank before touching the next. A frame's
// physical bank is independent of the ASID(s) referencing it.
fn address(i: usize) -> u64 {
    let bank = (i / PER_BANK) as u64;
    let offset = (i % PER_BANK) as u64 * PAGE_SIZE;
    if offset < SIZE {
        FIRST + bank * SIZE + offset
    } else {
        sparse::GRANT + bank * sparse::STRIDE + sparse::DATA + (offset - SIZE)
    }
}

fn index(pa: u64) -> usize {
    debug_assert!(pa.is_multiple_of(PAGE_SIZE));
    let (bank, offset) = if pa < FIRST + POOL {
        let delta = pa - FIRST;
        (delta / SIZE, delta % SIZE)
    } else {
        let delta = pa - sparse::GRANT;
        (
            delta / sparse::STRIDE,
            SIZE + (delta % sparse::STRIDE - sparse::DATA),
        )
    };
    bank as usize * PER_BANK + (offset / PAGE_SIZE) as usize
}

// A cached page can be referenced by dense metadata and sparse PTEs.
// Its archive key belongs to the physical frame, not to a particular VMA.
struct FrameInfo {
    refs: u32,
    sector: u32,
    pins: u32,
}
fn info(i: usize) -> *mut FrameInfo {
    assert!(i < COUNT);
    let bank = i / PER_BANK;
    let region = sparse::GRANT + bank as u64 * sparse::STRIDE + REFS;
    (region as *mut FrameInfo).wrapping_add(i % PER_BANK)
}

fn refs(i: usize) -> *mut u32 {
    // SAFETY: info bounds-checks the index into the supervisor grant.
    unsafe { core::ptr::addr_of_mut!((*info(i)).refs) }
}
fn sector(i: usize) -> *mut u32 {
    unsafe { core::ptr::addr_of_mut!((*info(i)).sector) }
}

pub(super) fn protected(pa: u64) -> bool {
    shared(pa) || unsafe { sector(index(pa)).read() != 0 }
}

pub(super) fn shared(pa: u64) -> bool {
    // SAFETY: this EL1 counter is disjoint from user frames and State.
    let i = index(pa);
    // A device/kernel pin shares the owner's writable bytes. It is not
    // an independent private mapping and must not cause a COW break.
    unsafe { refs(i).read() - (*info(i)).pins > 1 }
}

pub(super) fn have_pins() -> bool {
    with(|s| s.pins != 0)
}
pub(super) fn pinned(pa: u64) -> bool {
    // SAFETY: the caller owns an allocator frame, never a volume or zero leaf.
    unsafe { (*info(index(pa))).pins != 0 }
}
pub(super) struct Pin(Private);
impl Pin {
    pub(super) fn new(pa: u64) -> Result<Self, u32> {
        let i = index(pa);
        // SAFETY: a writable leaf holds the original reference throughout
        // acquisition. The dynamic CPU serializes pinning and PTE edits.
        unsafe {
            let next = refs(i).read().checked_add(1).ok_or(12u32)?;
            refs(i).write(next);
            (*info(i)).pins += 1;
        }
        with(|s| s.pins += 1);
        Ok(Self(Private::owned(pa)))
    }
    pub(super) fn address(&self) -> u64 {
        self.0.address()
    }
}
impl Drop for Pin {
    fn drop(&mut self) {
        // SAFETY: the owning Private drops its frame reference after this.
        unsafe {
            (*info(index(self.address()))).pins -= 1;
        }
        with(|s| s.pins -= 1);
    }
}

pub(super) fn retain(pa: u64) {
    let p = refs(index(pa));
    // SAFETY: a live leaf pins the frame. All updates run on the dynamic CPU.
    unsafe {
        debug_assert!(p.read() != 0);
        p.write(p.read().checked_add(1).expect("frame references"));
    }
}

// One-based tar sectors fit in u32 even when archive pointers don't.
// A fault can arrive in a non-preemptible copyout. The direct weak index
// lives in its own demand-zero grant and never borrows the boot allocator.
const _: () = assert!(ARCHIVE_MAX / 512 <= u32::MAX as usize);
fn entry(sector: u32) -> *mut u32 {
    (INDEX as *mut u32).wrapping_add(sector as usize - 1)
}

pub(super) fn forget(pa: u64) {
    // SAFETY: release of the last pin, or promotion by the only owner.
    let source = unsafe { sector(index(pa)).replace(0) };
    if source != 0 {
        with(|s| {
            // SAFETY: the last owner or writable promotion retires this entry.
            unsafe { entry(source).write(0) };
            s.cached -= 1;
        });
    }
}

pub(super) fn release(pa: u64) {
    let i = index(pa);
    let p = refs(i);
    // SAFETY: only the retiring mapping consumes this reference.
    unsafe {
        let n = p.read() - 1;
        p.write(n);
        if n != 0 {
            return;
        }
    }
    forget(pa);
    with(|s| {
        s.used[i / 64] &= !(1 << (i % 64));
        s.next = s.next.min(i / 64);
        s.live -= 1;
    });
}

pub(super) fn reserved() -> usize {
    with(|s| s.reserved)
}
pub(super) fn room(pages: usize) -> bool {
    with(|s| pages <= COUNT - s.live - s.reserved)
}

// Carve whole bitmap words from the high ends of the disjoint physical
// grants. All placements follow the same grid, so an untouched run is
// either demand-zero or the exact record emptied by the last retirement.
// Once ordinary pages have reached it, scrub before interpreting Rust data.
const WORDS: usize = spaces::BYTES.div_ceil(64 * PAGE_SIZE as usize);
const _: () = assert!(PER_BANK.is_multiple_of(64) && ENTRIES.is_multiple_of(64));
pub(super) fn record() -> Result<u64, u32> {
    let (pa, dirty) = with(|s| {
        for segment in (0..SEGMENTS).rev() {
            let first = segment * PER_BANK / 64;
            let middle = first + ENTRIES / 64;
            for (lo, end) in [(middle, first + PER_BANK / 64), (first, middle)] {
                let mut top = end;
                while top - lo >= WORDS {
                    let start = top - WORDS;
                    let run = &mut s.used[start..top];
                    if run.iter().all(|word| *word == 0) {
                        run.fill(u64::MAX);
                        s.reserved += WORDS * 64;
                        return Ok((address(start * 64), start * 64 < s.high));
                    }
                    top = start;
                }
            }
        }
        Err(12u32)
    })?;
    if dirty {
        unsafe { (pa as *mut u8).write_bytes(0, spaces::BYTES) }
    }
    Ok(pa)
}
pub(super) fn free_record(pa: u64) {
    let first = index(pa) / 64;
    with(|s| {
        s.used[first..first + WORDS].fill(0);
        s.reserved -= WORDS * 64;
        s.next = s.next.min(first);
    })
}

// Single-CPU callers check room for the whole fault or fork before commit.
pub(super) fn allocate(data: &[u8]) -> u64 {
    let pa = with(|s| {
        while s.used[s.next] == u64::MAX {
            s.next += 1;
        }
        let bit = s.used[s.next].trailing_ones() as usize;
        s.used[s.next] |= 1 << bit;
        let i = s.next * 64 + bit;
        s.live += 1;
        s.high = s.high.max(i + 1);
        // SAFETY: the free bit grants exclusive use of the frame.
        unsafe { refs(i).write(1) };
        address(i)
    });
    assert!(data.len() <= PAGE_SIZE as usize);
    // SAFETY: unpublished. The input is immutable archive or exec data.
    unsafe {
        let dst = pa as *mut u8;
        dst.copy_from_nonoverlapping(data.as_ptr(), data.len());
        dst.add(data.len())
            .write_bytes(0, PAGE_SIZE as usize - data.len());
    }
    pa
}

pub(super) fn duplicate(pa: u64) -> u64 {
    // SAFETY: only for a pinned read-only source with a supervisor alias.
    allocate(unsafe { core::slice::from_raw_parts(pa as *const u8, PAGE_SIZE as usize) })
}

pub(super) struct Private {
    pfn: NonZeroU32,
}

// The fixed dense map is initialized and reset with zero-filled pages.
// Check the compiler's representation of its optional owning field.
const _: () = {
    let empty = unsafe { core::mem::zeroed::<Option<Private>>() };
    assert!(empty.is_none());
    core::mem::forget(empty);
};

impl Clone for Private {
    fn clone(&self) -> Self {
        retain(self.address());
        Self { pfn: self.pfn }
    }
}
impl Drop for Private {
    fn drop(&mut self) {
        release(self.address())
    }
}

// Exec can only write an unpublished, unshared frame. Consuming
// this wrapper transfers the sole pin to the installed page.
pub(crate) struct StagedPage(Private);
impl StagedPage {
    pub(crate) fn stage() -> Result<Self, u32> {
        if !room(1) {
            return Err(12);
        }
        Ok(Self(Private::new(&[])))
    }
    pub(crate) fn staging_bytes(&mut self) -> &mut [u8] {
        // SAFETY: no clone or translation can exist before install.
        unsafe { core::slice::from_raw_parts_mut(self.0.address() as *mut u8, PAGE_SIZE as usize) }
    }
    pub(super) fn install(self) -> Private {
        self.0
    }
}

impl Private {
    pub(super) fn new(data: &[u8]) -> Self {
        Self::owned(allocate(data))
    }

    pub(super) fn owned(pa: u64) -> Self {
        Self {
            pfn: NonZeroU32::new((pa / PAGE_SIZE) as u32).unwrap(),
        }
    }

    pub(super) fn archive(data: &[u8]) -> Self {
        let source = data.as_ptr() as usize;
        if data.len() != PAGE_SIZE as usize
            || !source.is_multiple_of(512)
            || !(ARCHIVE..=ARCHIVE + ARCHIVE_MAX - PAGE_SIZE as usize).contains(&source)
        {
            return Self::new(data);
        }
        let sector_key = ((source - ARCHIVE) / 512 + 1) as u32;
        // SAFETY: only the dynamic vCPU accesses this index. The input
        // is a valid slice of the granted archive, not just a raw IPA.
        let slot = entry(sector_key);
        let pfn = unsafe { NonZeroU32::new(slot.read()) };
        if let Some(pfn) = pfn {
            retain(u64::from(pfn.get()) * PAGE_SIZE);
            Self { pfn }
        } else {
            let frame = Self::new(data);
            with(|s| {
                unsafe {
                    sector(index(frame.address())).write(sector_key);
                    slot.write(frame.pfn.get());
                }
                s.cached += 1;
            });
            frame
        }
    }

    // Transfer the owning pin to a sparse leaf. Its retirement path
    // calls release even for an inaccessible PROT_NONE entry.
    pub(super) fn into_leaf(self) -> u64 {
        let pa = self.address();
        core::mem::forget(self);
        pa
    }

    pub(super) fn address(&self) -> u64 {
        u64::from(self.pfn.get()) * PAGE_SIZE
    }

    pub(super) fn protected(&self) -> bool {
        protected(self.address())
    }

    pub(super) fn promote(&mut self) {
        if shared(self.address()) {
            *self = Self::owned(duplicate(self.address()));
        } else {
            forget(self.address());
        }
    }
}
