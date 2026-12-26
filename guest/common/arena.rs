// SPDX-License-Identifier: GPL-3.0-or-later
//! Pools and direct-map addresses stay stable. Free physical extents may
//! shed their host backing and fault it back in under the original grant.
//! No allocation waits for a CPU to unlock a free list. A suspended CPU
//! can only retain the pages or slots it has already claimed.
#[cfg(not(test))]
use core::cell::UnsafeCell;
use core::{
    alloc::{GlobalAlloc, Layout},
    mem::size_of,
    ops::Range,
    ptr::null_mut,
    sync::atomic::{
        AtomicIsize, AtomicPtr, AtomicU16, AtomicU64, AtomicUsize,
        Ordering::{AcqRel, Acquire, Relaxed, Release},
    },
};

// Slab metadata and caches are only touched by normal execution. A
// supervisor stack fault can interrupt even a single CPU inside the
// allocator. Its only allocation path is a raw page claim, so page bits
// and accounting always use indivisible updates, independently of SMP.
#[cfg(not(test))]
use super::PARALLEL_HEAP;
#[cfg(test)]
const PARALLEL_HEAP: bool = true;

macro_rules! replace {
    ($word:expr, $old:expr, $new:expr, $order:expr) => {{
        if PARALLEL_HEAP {
            $word.compare_exchange_weak($old, $new, $order, Relaxed)
        } else {
            // No other actor can have changed this word since the load.
            $word.store($new, Relaxed);
            Ok($old)
        }
    }};
}
#[inline]
fn clear_bits(word: &AtomicU64, bits: u64) -> u64 {
    if PARALLEL_HEAP {
        word.fetch_and(!bits, Release)
    } else {
        let old = word.load(Relaxed);
        word.store(old & !bits, Relaxed);
        old
    }
}

#[inline]
fn account(counter: &AtomicUsize, bytes: usize) -> usize {
    counter.fetch_add(bytes, Relaxed).wrapping_add(bytes)
}

const PAGE: usize = 4096;
const MIN: usize = 16;
// Round by page occupancy instead of rounding every object to a power
// of two. Neighbouring sizes can share a slab if the larger stride fits
// the same number of objects and preserves every possible alignment of
// the smaller padded size. Build the lookup once, from large to small.
#[derive(Clone, Copy)]
struct Block {
    bytes: usize,
    class: usize,
    capacity: usize,
}
const BUCKETS: usize = PAGE / 2 / MIN;
const SLABS: [Block; BUCKETS] = {
    let mut block = Block {
        bytes: PAGE / 2,
        class: 0,
        capacity: 2,
    };
    let mut table = [block; BUCKETS];
    let mut i = BUCKETS;
    while i != 0 {
        let bytes = i * MIN;
        if PAGE / bytes != block.capacity || bytes.trailing_zeros() > block.bytes.trailing_zeros() {
            block = Block {
                bytes,
                class: block.class + 1,
                capacity: PAGE / bytes,
            };
        }
        i -= 1;
        table[i] = block;
    }
    table
};
const CLASSES: usize = SLABS[0].class + 1;
const FRAME_BATCH: usize = 16;
const FRAME_CAP: usize = FRAME_BATCH * 4;
const ACCOUNT_BATCH: isize = 64 * 1024;
const WORD: usize = u64::BITS as usize;
const COUNT: u16 = (PAGE / MIN * 2 - 1) as u16;
const _: () = assert!(CLASSES <= (u16::MAX / (COUNT + 1)) as usize);
type Slots = [AtomicU64; PAGE / MIN / WORD];
type Available = [AtomicU64; CLASSES];
#[path = "elastic.rs"]
mod elastic;
#[path = "growth.rs"]
pub(crate) mod growth;
#[path = "arena_index.rs"]
mod index;
#[path = "ram.rs"]
pub(crate) mod ram;

#[derive(Clone, Copy)]
struct Bin {
    head: *mut u8,
    count: u16,
}
impl Bin {
    const EMPTY: Self = Self {
        head: null_mut(),
        count: 0,
    };
    #[inline]
    unsafe fn push(&mut self, ptr: *mut u8) {
        // SAFETY: `ptr` is an exclusively owned, at least MIN-byte aligned slot.
        unsafe { ptr.cast::<*mut u8>().write(self.head) };
        self.head = ptr;
        self.count += 1;
    }
    #[inline]
    unsafe fn pop(&mut self) -> Option<*mut u8> {
        if self.head.is_null() {
            return None;
        }
        let ptr = self.head;
        // SAFETY: `ptr` was stored by `push` with a valid next pointer.
        self.head = unsafe { ptr.cast::<*mut u8>().read() };
        self.count -= 1;
        Some(ptr)
    }
}

#[inline]
fn bin_cap(bytes: usize) -> u16 {
    (16384 / bytes).clamp(8, 64) as u16
}

// A frame can be cold or have no host backing. Linking it through its
// payload faults it in just to free it. Keep only the addresses here,
// including on refill. The pool bitmap owns every cached frame until drain.
struct Frames {
    slots: [usize; FRAME_CAP],
    count: usize,
}
impl Frames {
    fn push(&mut self, addr: usize) {
        self.slots[self.count] = addr;
        self.count += 1;
    }
    fn pop(&mut self) -> Option<usize> {
        self.count = self.count.checked_sub(1)?;
        Some(self.slots[self.count])
    }
}

#[repr(align(128))]
struct CpuCache {
    bins: [Bin; CLASSES],
    requests: u64,
    releases: u64,
    used_delta: isize,
    frames: Frames,
}
impl CpuCache {
    const fn new() -> Self {
        Self {
            bins: [Bin::EMPTY; CLASSES],
            requests: 0,
            releases: 0,
            used_delta: 0,
            frames: Frames {
                slots: [0; FRAME_CAP],
                count: 0,
            },
        }
    }
}

#[cfg(not(test))]
struct SyncCache(UnsafeCell<CpuCache>);
// SAFETY: In the kernel, `CACHES[cpu]` is accessed exclusively by
// `cpu == super::trames_guest_cpu()` while maskable interrupts are disabled in
// supervisor mode, preventing both cross-CPU sharing and local reentrancy.
#[cfg(not(test))]
unsafe impl Sync for SyncCache {}

#[cfg(not(test))]
static CACHES: [SyncCache; super::CPUS] =
    [const { SyncCache(UnsafeCell::new(CpuCache::new())) }; super::CPUS];

const CLASS_BLOCKS: [Block; CLASSES] = {
    let mut blocks = [SLABS[0]; CLASSES];
    let mut i = 0;
    while i < BUCKETS {
        let b = SLABS[i];
        blocks[b.class] = b;
        i += 1;
    }
    blocks
};

// The page bitmap is authoritative. Partial and summary bits are search
// hints only. Never use them as proof that a slab is still present.
#[repr(C)]
struct Group {
    pages: AtomicU64,
    // Monotone. Published by the same release that makes a frame free.
    // Once any page comes back, never assume this group is still zero.
    recycled: core::sync::atomic::AtomicBool,
    partial: Available,
    state: [AtomicU16; WORD],
}

struct Pool {
    next: *mut Pool,
    start: usize,
    end: usize,
    base: usize,
    pages: usize,
    // The boot archive is returned once. Any intervening supervisor
    // tables stay reserved for the whole board lifetime.
    prefix: usize,
    zeroed: bool,
    returned: AtomicUsize,
    groups: *mut Group,
    summary: *mut Available,
    chunk_summary: *mut Available,
    slots: *mut Slots,
    returns: elastic::Returns,
    advice: growth::Advice,
    reserved: AtomicUsize,
    low: AtomicUsize,
    high: AtomicUsize,
    extent: AtomicUsize,
}
// SAFETY: links and layout stay immutable. Shared mutation is confined
// to atomics within the grant. Slab bitmap lifetime is pinned by state.
unsafe impl Sync for Pool {}

fn charge(layout: Layout) -> Block {
    let n = layout.size().max(MIN);
    if n <= PAGE / 2 && layout.align() <= PAGE / 2 {
        SLABS[(n.next_multiple_of(layout.align()) - 1) / MIN]
    } else {
        Block {
            bytes: n.next_multiple_of(PAGE),
            class: CLASSES,
            capacity: 0,
        }
    }
}

#[cfg(any(test, arena_probe))]
fn class_layout(class: usize) -> Layout {
    let bytes = SLABS.iter().find(|s| s.class == class).unwrap().bytes;
    Layout::from_size_align(bytes, 1 << bytes.trailing_zeros()).unwrap()
}

fn mask(start: usize, end: usize) -> u64 {
    (u64::MAX << (start % WORD)) & (u64::MAX >> (end.wrapping_neg() % WORD))
}

#[inline]
fn refresh_hint(word: &AtomicU64, bit: u64, active: impl Fn() -> bool) {
    loop {
        let needed = active();
        if !PARALLEL_HEAP {
            let old = word.load(Relaxed);
            word.store(if needed { old | bit } else { old & !bit }, Relaxed);
            return;
        }
        if needed {
            word.fetch_or(bit, AcqRel);
        } else {
            word.fetch_and(!bit, AcqRel);
        }
        if needed == active() {
            return;
        }
    }
}

impl Pool {
    // SAFETY: the caller owns a permanently mapped range. Only the boot
    // owner donates grants, including while other CPUs use earlier grants.
    unsafe fn attach(
        range: Range<usize>,
        next: *mut Pool,
        zeroed: bool,
        prefix: usize,
    ) -> Option<*mut Self> {
        if range.start == 0 || !range.start.is_multiple_of(PAGE) || !range.end.is_multiple_of(PAGE)
        {
            return None;
        }
        let bytes = range.end.checked_sub(range.start)?;
        if bytes > isize::MAX as usize {
            return None;
        }
        let mut pages = bytes.checked_sub(size_of::<Self>())? / (PAGE + size_of::<Slots>());
        // Find the largest usable extent accounting for the final partial
        // group. All metadata is in the grant, outside all payload pages.
        let mut lo = 0;
        while lo < pages {
            let n = lo + (pages - lo).div_ceil(2);
            let groups = n.div_ceil(WORD);
            let chunks = groups.div_ceil(WORD);
            let top = if chunks > 1 { chunks.div_ceil(WORD) } else { 0 };
            let need = size_of::<Self>()
                + n * (PAGE + size_of::<Slots>())
                + groups * size_of::<Group>()
                + (chunks + top) * size_of::<Available>()
                + elastic::Returns::words(n) * size_of::<AtomicU64>();
            if need <= bytes {
                lo = n;
            } else {
                pages = n - 1;
            }
        }
        if pages <= prefix {
            return None;
        }
        // A boot archive occupies the beginning of the grant. Put the
        // allocator metadata at the other end so the archive can later
        // coalesce with the entire heap. Never touch the reserved prefix
        // (it can also include permanently pinned boot page tables).
        let (base, metadata) = if prefix == 0 {
            (range.end - pages * PAGE, range.start)
        } else {
            (range.start, range.start + pages * PAGE)
        };
        let pool = metadata as *mut Self;
        let n = pages.div_ceil(WORD);
        let chunks = n.div_ceil(WORD);
        let top = if chunks > 1 { chunks.div_ceil(WORD) } else { 0 };
        // SAFETY: all metadata arrays are 8-byte aligned. All-zero is valid
        // for the atomic indices. Initialize Slots lazily for slab pages
        // only, to leave RAM for large runs demand-zero on the monitor.
        const _: () = assert!(core::mem::align_of::<Pool>() >= 8);
        unsafe {
            let groups = pool.add(1).cast::<Group>();
            let summary = groups.add(n).cast::<Available>();
            let chunk_summary = if top != 0 {
                summary.add(chunks)
            } else {
                null_mut()
            };
            let slots = summary.add(chunks + top).cast::<Slots>();
            let hints = slots.add(pages).cast::<AtomicU64>();
            if !zeroed {
                hints.write_bytes(0, elastic::Returns::words(pages));
                groups.write_bytes(0, n);
                summary.write_bytes(0, chunks + top);
                // Session RAM arrives zeroed. For later non-pristine grants
                // initialize the whole-page alias counter in the slab bytes.
                slots.write_bytes(0, pages);
            }
            pool.write(Self {
                next,
                start: range.start,
                end: range.end,
                base,
                pages,
                prefix,
                zeroed,
                returned: AtomicUsize::new(0),
                groups,
                summary,
                chunk_summary,
                slots,
                returns: elastic::Returns::new(base, prefix, pages, hints),
                advice: growth::Advice::grant(range.start, range.end),
                reserved: AtomicUsize::new(0),
                low: AtomicUsize::new(prefix / WORD),
                high: AtomicUsize::new(n - 1),
                extent: AtomicUsize::new(prefix),
            });
        }
        if prefix != 0 {
            // SAFETY: not published yet, all page bits are initially clear.
            unsafe { &*pool }.claim(0, prefix).ok()?;
        }
        Some(pool)
    }
    fn group(&self, group: usize) -> &Group {
        debug_assert!(group < self.pages.div_ceil(WORD));
        // SAFETY: initialized on attach, valid throughout the grant.
        unsafe { &*self.groups.add(group) }
    }
    fn summary(&self, chunk: usize, class: usize) -> &AtomicU64 {
        debug_assert!(chunk < self.pages.div_ceil(WORD * WORD));
        // SAFETY: every group is covered by one summary bit.
        unsafe { &(*self.summary.add(chunk))[class] }
    }
    fn top_summary(&self, word: usize, class: usize) -> &AtomicU64 {
        debug_assert!(!self.chunk_summary.is_null());
        // SAFETY: every summary chunk is covered by one top_summary bit when chunks > 1.
        unsafe { &(*self.chunk_summary.add(word))[class] }
    }

    // Return the first conflicting page, rolling back just our prefix.
    // No two reservations can strand each other: words are claimed in
    // ascending order and contention never waits for the other claimant.
    fn claim(&self, start: usize, end: usize) -> Result<(), usize> {
        debug_assert!(start < end && end <= self.pages);
        let mut at = start;
        while at < end {
            let word = &self.group(at / WORD).pages;
            let stop = (at / WORD * WORD + WORD).min(end);
            let bits = mask(at, stop);
            let mut live = word.load(Relaxed);
            loop {
                let conflict = live & bits;
                if conflict != 0 {
                    self.clear(start, at);
                    return Err(at / WORD * WORD + conflict.trailing_zeros() as usize);
                }
                match word.compare_exchange_weak(live, live | bits, Acquire, Relaxed) {
                    Ok(_) => break,
                    Err(new) => live = new,
                }
            }
            at = stop;
        }
        account(&self.reserved, (end - start) * PAGE);
        Ok(())
    }
    fn clear(&self, mut at: usize, end: usize) {
        while at < end {
            let stop = (at / WORD * WORD + WORD).min(end);
            let bits = mask(at, stop);
            let group = self.group(at / WORD);
            group.recycled.store(true, Relaxed);
            let old = group.pages.fetch_and(!bits, Release);
            debug_assert_eq!(old & bits, bits);
            at = stop;
        }
    }
    // Search positions, never ownership. Every CPU refills from this pool,
    // including when another CPU drained the frames. Only a successful bit
    // claim can take a page (elastic loans keep their bits set).
    #[inline]
    fn revisit(&self, lo: usize, hi: usize) {
        if hi > self.high.load(Relaxed) {
            self.high.fetch_max(hi, Relaxed);
        }
        if lo < self.low.load(Relaxed) {
            self.low.fetch_min(lo, Relaxed);
        }
    }
    fn release(&self, start: usize, n: usize) {
        account(&self.reserved, (n * PAGE).wrapping_neg());
        self.clear(start, start + n);
        self.revisit(start / WORD, (start + n - 1) / WORD);
        self.returns.note(start, start + n);
        if n > 1 {
            self.revisit_extent(start);
        }
    }
    // Use the frame end of the arena for small file runs, preserving the
    // large aligned holes at the object end. Each claim fits one bitmap
    // word. The caller can fall back to ordinary scattered frames.
    fn file_frames(&self, n: usize, zero: bool) -> Option<usize> {
        debug_assert!(n > 0);
        if n > WORD {
            let first = self.run(
                n,
                if n == elastic::MIN_PAGES {
                    elastic::BLOCK
                } else {
                    PAGE
                },
            )?;
            // SAFETY: these are newly claimed, independently owned frames.
            if zero {
                unsafe { ((self.base + first * PAGE) as *mut u8).write_bytes(0, n * PAGE) }
            }
            return Some(first);
        }
        let origin = self.high.load(Relaxed);
        let mut index = origin;
        let groups = self.pages.div_ceil(WORD);
        for _ in 0..groups {
            let group = self.group(index);
            let word = &group.pages;
            let valid = mask(0, (self.pages - index * WORD).min(WORD));
            let mut live = word.load(Relaxed);
            loop {
                let mut free = !live & valid;
                // Highest contiguous run. Skip occupied stretches and
                // short islands in one operation, including at bit 63.
                let pick = loop {
                    if free == 0 {
                        break 0;
                    }
                    let skip = free.leading_zeros() as usize;
                    let width = (free << skip).leading_ones() as usize;
                    if width >= n {
                        break mask(WORD - skip - n, WORD - skip);
                    }
                    free &= !mask(WORD - skip - width, WORD - skip);
                };
                if pick == 0 {
                    break;
                }
                match word.compare_exchange_weak(live, live | pick, Acquire, Relaxed) {
                    Err(new) => live = new,
                    Ok(_) => {
                        if origin != index {
                            let _ = self.high.compare_exchange(origin, index, Relaxed, Relaxed);
                        }
                        account(&self.reserved, n * PAGE);
                        let first = index * WORD + pick.trailing_zeros() as usize;
                        let addr = self.base + first * PAGE;
                        self.advice.touch(addr, n * PAGE);
                        if zero && (!self.zeroed || group.recycled.load(Relaxed)) {
                            // SAFETY: the acquire above excludes prior owners.
                            unsafe { (addr as *mut u8).write_bytes(0, n * PAGE) }
                        }
                        return Some(first);
                    }
                }
            }
            index = index.checked_sub(1).unwrap_or(groups - 1);
        }
        None
    }
    fn release_run_frame(&self, page: usize) {
        self.release(page, 1);
        // Large file runs come from the extent cursor, but their last
        // owners release individual frames in arbitrary order.
        self.revisit_extent(page);
    }
    fn revisit_extent(&self, start: usize) {
        if start < self.extent.load(Relaxed) {
            if PARALLEL_HEAP {
                self.extent.fetch_min(start, Relaxed);
            } else {
                self.extent.store(start, Relaxed);
            }
        }
    }
    fn single(&self, frame: bool) -> Option<usize> {
        // Take hardware frames from the opposite edge to growing objects.
        let cursor = if frame { &self.high } else { &self.low };
        let origin = cursor.load(Relaxed);
        let mut group = origin;
        let groups = self.pages.div_ceil(WORD);
        for _ in 0..groups {
            let word = &self.group(group).pages;
            let valid = mask(0, (self.pages - group * WORD).min(WORD));
            let mut live = word.load(Relaxed);
            while live & valid != valid {
                let free = !live & valid;
                let slot = if frame {
                    63 - free.leading_zeros()
                } else {
                    free.trailing_zeros()
                };
                match word.compare_exchange_weak(live, live | (1 << slot), Acquire, Relaxed) {
                    Ok(_) => {
                        if origin != group {
                            let _ = cursor.compare_exchange(origin, group, Relaxed, Relaxed);
                        }
                        account(&self.reserved, PAGE);
                        return Some(group * WORD + slot as usize);
                    }
                    Err(new) => live = new,
                }
            }
            group = if frame {
                group.checked_sub(1).unwrap_or(groups - 1)
            } else if group + 1 == groups {
                0
            } else {
                group + 1
            };
        }
        None
    }
    fn run(&self, n: usize, align: usize) -> Option<usize> {
        if n == 1 && align <= PAGE {
            return self.single(align == PAGE);
        }
        let last = self.pages.checked_sub(n)?;
        let hint = self.extent.load(Relaxed).min(last);
        // Wrap by candidate start, never by extent end. In particular a
        // large allocation can span the hint or reclaim the entire grant.
        let start = self
            .search(hint, last + 1, n, align)
            .or_else(|| self.search(0, hint, n, align))?;
        self.advice.touch(self.base + start * PAGE, n * PAGE);
        self.extent.store(start + n, Relaxed);
        Some(start)
    }
    fn search(&self, mut at: usize, stop: usize, n: usize, align: usize) -> Option<usize> {
        while at < stop {
            let addr = (self.base + at * PAGE).checked_next_multiple_of(align.max(PAGE))?;
            at = (addr - self.base) / PAGE;
            if at >= stop {
                break;
            }
            // Skip an occupied prefix without performing atomic writes.
            let live = self.group(at / WORD).pages.load(Relaxed) >> (at % WORD);
            if live & 1 != 0 {
                at += live.trailing_ones() as usize;
                continue;
            }
            match self.claim(at, at + n) {
                Ok(()) => return Some(at),
                Err(busy) => at = busy + 1,
            }
        }
        None
    }
    fn resize(&self, addr: usize, old: usize, new: usize) -> bool {
        if old == new {
            return true;
        }
        if old < PAGE || new < PAGE {
            return false;
        }
        let start = (addr - self.base) / PAGE;
        let end = start + old / PAGE;
        let next = start + new / PAGE;
        if next > self.pages {
            return false;
        }
        if next > end {
            if self.claim(end, next).is_err() {
                return false;
            }
            self.advice.touch(addr + old, new - old);
            true
        } else {
            self.release(next, end - next);
            true
        }
    }

    fn tag(class: usize) -> u16 {
        (class as u16 + 1) * (COUNT + 1)
    }
    fn partial(state: u16, block: Block) -> bool {
        state & !COUNT == Self::tag(block.class) && (state & COUNT) < block.capacity as u16
    }
    // Only transitions between empty, partial and full change the index.
    // A peer may have completed a later transition first. Recheck after
    // each publication so no last free slot disappears from the index.
    fn refresh(&self, page: usize, block: Block) {
        let class = block.class;
        let index = page / WORD;
        let group = self.group(index);
        let state = &group.state[page % WORD];
        let pages = &group.partial[class];
        refresh_hint(pages, 1 << (page % WORD), || {
            Self::partial(state.load(Acquire), block)
        });
        let chunk = index / WORD;
        let summary = self.summary(chunk, class);
        refresh_hint(summary, 1 << (index % WORD), || pages.load(Acquire) != 0);
        if !self.chunk_summary.is_null() {
            let top = self.top_summary(chunk / WORD, class);
            refresh_hint(top, 1 << (chunk % WORD), || summary.load(Acquire) != 0);
        }
    }
    fn pin_slot(&self, page: usize, block: Block) -> Option<usize> {
        let state = &self.group(page / WORD).state[page % WORD];
        let mut seen = state.load(Relaxed);
        // The count includes reservations which have not selected a slot.
        // A stale hint may select a *new* slab of the same class, but only
        // a successful acquire pins its current, initialized bitmap.
        loop {
            if !Self::partial(seen, block) {
                return None;
            }
            match replace!(state, seen, seen + 1, Acquire) {
                Ok(_) => break,
                Err(now) => seen = now,
            }
        }
        let Block {
            bytes, capacity, ..
        } = block;
        if (seen & COUNT) as usize + 1 == capacity {
            self.refresh(page, block);
        }
        // SAFETY: the pin prevents this page from being returned or retyped.
        let slots = unsafe { &*self.slots.add(page) };
        // Each reservation guarantees a vacancy. If concurrent frees move
        // the vacancy across a word boundary, restart the bounded scan.
        loop {
            for (i, word) in slots[..capacity.div_ceil(WORD)].iter().enumerate() {
                let mut live = word.load(Relaxed);
                while live != u64::MAX {
                    let bit = live.trailing_ones() as usize;
                    match replace!(word, live, live | (1 << bit), Acquire) {
                        Ok(_) => {
                            debug_assert!(i * WORD + bit < capacity);
                            return Some(self.base + page * PAGE + (i * WORD + bit) * bytes);
                        }
                        Err(new) => live = new,
                    }
                }
            }
        }
    }
    fn slab(&self, block: Block) -> Option<usize> {
        let class = block.class;
        for chunk in 0..self.pages.div_ceil(WORD * WORD) {
            let mut groups = self.summary(chunk, class).load(Acquire);
            while groups != 0 {
                let index = chunk * WORD + groups.trailing_zeros() as usize;
                let mut pages = self.group(index).partial[class].load(Acquire);
                while pages != 0 {
                    let page = index * WORD + pages.trailing_zeros() as usize;
                    if let Some(addr) = self.pin_slot(page, block) {
                        return Some(addr);
                    }
                    pages &= pages - 1;
                }
                groups &= groups - 1;
            }
        }
        let page = self.single(false)?;
        self.advice.touch(self.base + page * PAGE, PAGE);
        // SAFETY: exclusive page, before publication. Slot zero belongs
        // to this allocation. No previous pin survives page release.
        unsafe {
            let slots = self.slots.add(page);
            slots.write_bytes(0, 1);
            // A non-power-of-two capacity can end partway through any
            // bitmap word (for example 85 slots of 48 bytes). Reserve
            // all trailing bits before publishing the first pin.
            let last = (block.capacity - 1) / WORD;
            (*slots)[last].store(!mask(0, block.capacity), Relaxed);
            (*slots)[0].store((*slots)[0].load(Relaxed) | 1, Relaxed);
        }
        let state = &self.group(page / WORD).state[page % WORD];
        debug_assert_eq!(state.load(Relaxed), 0);
        state.store(Self::tag(class) | 1, Release);
        self.refresh(page, block);
        Some(self.base + page * PAGE)
    }
    fn single_batch(&self, want: usize, out: &mut Frames) -> Option<usize> {
        let cursor = &self.high;
        let groups = self.pages.div_ceil(WORD);
        let origin = cursor.load(Relaxed);
        let mut group = origin;
        for _ in 0..groups {
            let word = &self.group(group).pages;
            let valid = mask(0, (self.pages - group * WORD).min(WORD));
            let mut live = word.load(Relaxed);
            while live & valid != valid {
                let mut free = !live & valid;
                let mut pick = 0u64;
                let mut got = 0usize;
                while free != 0 && got < want {
                    let slot = 63 - free.leading_zeros();
                    let bit = 1u64 << slot;
                    pick |= bit;
                    free ^= bit;
                    got += 1;
                }
                match word.compare_exchange_weak(live, live | pick, Acquire, Relaxed) {
                    Ok(_) => {
                        if group != origin {
                            let _ = cursor.compare_exchange(origin, group, Relaxed, Relaxed);
                        }
                        self.advice.touch(
                            self.base + (group * WORD + pick.trailing_zeros() as usize) * PAGE,
                            PAGE,
                        );
                        account(&self.reserved, got * PAGE);
                        let mut first = 0usize;
                        let mut bits = pick;
                        while bits != 0 {
                            let slot = bits.trailing_zeros() as usize;
                            bits &= bits - 1;
                            let addr = self.base + (group * WORD + slot) * PAGE;
                            if first == 0 {
                                first = addr;
                            } else {
                                out.push(addr);
                            }
                        }
                        return Some(first);
                    }
                    Err(new) => live = new,
                }
            }
            group = group.checked_sub(1).unwrap_or(groups - 1);
        }
        None
    }
    fn pin_batch(&self, page: usize, block: Block, want: usize, out: &mut Bin) -> Option<usize> {
        let state = &self.group(page / WORD).state[page % WORD];
        let mut seen = state.load(Relaxed);
        let take;
        loop {
            if !Self::partial(seen, block) {
                return None;
            }
            let used = (seen & COUNT) as usize;
            let n = want.min(block.capacity - used);
            match replace!(state, seen, seen + n as u16, Acquire) {
                Ok(_) => {
                    take = n;
                    break;
                }
                Err(now) => seen = now,
            }
        }
        let Block {
            bytes, capacity, ..
        } = block;
        if (seen & COUNT) as usize + take == capacity {
            self.refresh(page, block);
        }
        // SAFETY: `take` reservations pin the slab and guarantee >= `take` free bits.
        let slots = unsafe { &*self.slots.add(page) };
        let words = capacity.div_ceil(WORD);
        let mut first = 0usize;
        let mut remaining = take;
        while remaining > 0 {
            for (i, word) in slots[..words].iter().enumerate() {
                let mut live = word.load(Relaxed);
                while live != u64::MAX && remaining > 0 {
                    let mut free = !live;
                    let mut pick = 0u64;
                    let mut got = 0usize;
                    while free != 0 && got < remaining {
                        let bit = free & free.wrapping_neg();
                        pick |= bit;
                        free ^= bit;
                        got += 1;
                    }
                    match replace!(word, live, live | pick, Acquire) {
                        Ok(_) => {
                            remaining -= got;
                            let mut bits = pick;
                            while bits != 0 {
                                let bit = bits.trailing_zeros() as usize;
                                bits &= bits - 1;
                                debug_assert!(i * WORD + bit < capacity);
                                let addr = self.base + page * PAGE + (i * WORD + bit) * bytes;
                                if first == 0 {
                                    first = addr;
                                } else {
                                    // SAFETY: newly claimed exclusive slot, >= MIN-aligned.
                                    unsafe { out.push(addr as *mut u8) };
                                }
                            }
                            if remaining == 0 {
                                return Some(first);
                            }
                            live |= pick;
                        }
                        Err(new) => live = new,
                    }
                }
            }
        }
        Some(first)
    }
    fn slab_batch(
        &self,
        block: Block,
        want: usize,
        cpu_hint: usize,
        out: &mut Bin,
    ) -> Option<usize> {
        let class = block.class;
        let chunks = self.pages.div_ceil(WORD * WORD);
        let grot = ((cpu_hint * 7) & 63) as u32;
        let prot = ((cpu_hint * 13) & 63) as u32;
        let try_chunk = |chunk: usize, out: &mut Bin| -> Option<usize> {
            let groups = self.summary(chunk, class).load(Acquire);
            if groups == 0 {
                return None;
            }
            let mut rg = groups.rotate_right(grot);
            while rg != 0 {
                let gbit = (rg.trailing_zeros() + grot) & 63;
                let index = chunk * WORD + gbit as usize;
                let pages = self.group(index).partial[class].load(Acquire);
                let mut rp = pages.rotate_right(prot);
                while rp != 0 {
                    let pbit = (rp.trailing_zeros() + prot) & 63;
                    let page = index * WORD + pbit as usize;
                    if let Some(addr) = self.pin_batch(page, block, want, out) {
                        return Some(addr);
                    }
                    rp &= rp - 1;
                }
                rg &= rg - 1;
            }
            None
        };
        if !self.chunk_summary.is_null() {
            let top_words = chunks.div_ceil(WORD);
            let start_w = if top_words > 1 {
                cpu_hint % top_words
            } else {
                0
            };
            let crot = ((cpu_hint * 5) & 63) as u32;
            for step in 0..top_words {
                let w = (start_w + step) % top_words;
                let active = self.top_summary(w, class).load(Acquire);
                if active == 0 {
                    continue;
                }
                let mut rc = active.rotate_right(crot);
                while rc != 0 {
                    let cbit = (rc.trailing_zeros() + crot) & 63;
                    let chunk = w * WORD + cbit as usize;
                    if let Some(addr) = try_chunk(chunk, out) {
                        return Some(addr);
                    }
                    rc &= rc - 1;
                }
            }
        } else if chunks != 0 {
            if let Some(addr) = try_chunk(0, out) {
                return Some(addr);
            }
        }
        let page = self.single(false)?;
        self.advice.touch(self.base + page * PAGE, PAGE);
        let take = want.min(block.capacity).max(1);
        // SAFETY: exclusive page before publication. Slots 0..take belong to this batch.
        unsafe {
            let slots = self.slots.add(page);
            slots.write_bytes(0, 1);
            let last = (block.capacity - 1) / WORD;
            (*slots)[last].store(!mask(0, block.capacity), Relaxed);
            let mut rem = take;
            let mut w = 0usize;
            while rem > 0 {
                let n = rem.min(WORD);
                let bits = if n == WORD { u64::MAX } else { (1u64 << n) - 1 };
                (*slots)[w].store((*slots)[w].load(Relaxed) | bits, Relaxed);
                rem -= n;
                w += 1;
            }
        }
        let state = &self.group(page / WORD).state[page % WORD];
        debug_assert_eq!(state.load(Relaxed), 0);
        state.store(Self::tag(class) | take as u16, Release);
        if take < block.capacity {
            self.refresh(page, block);
        }
        let base = self.base + page * PAGE;
        for slot in (1..take).rev() {
            // SAFETY: exclusively claimed slot, >= MIN-aligned.
            unsafe { out.push((base + slot * block.bytes) as *mut u8) };
        }
        Some(base)
    }
    #[inline]
    fn release_slab(&self, page: usize, block: Block) {
        self.refresh(page, block);
        if block.capacity < WORD {
            // The first bitmap word doubles as the pin counter on a whole
            // page. Clear the padding bits when the last slab slot goes.
            // SAFETY: state is zero and this CPU still owns the page bit.
            unsafe { (*self.slots.add(page))[0].store(0, Relaxed) };
        }
        self.release(page, 1);
    }

    fn free_slab_mask(
        &self,
        page: usize,
        block: Block,
        masks: &[u64; PAGE / MIN / WORD],
        cnt: u16,
    ) {
        let Block {
            class, capacity, ..
        } = block;
        // SAFETY: caller owns all `cnt` live slots represented by `masks`.
        let slots = unsafe { &*self.slots.add(page) };
        for (w, &bits) in masks.iter().enumerate() {
            if bits != 0 {
                let old = clear_bits(&slots[w], bits);
                debug_assert_eq!(old & bits, bits);
            }
        }
        let state = &self.group(page / WORD).state[page % WORD];
        let mut seen = state.load(Relaxed);
        loop {
            debug_assert_eq!(seen & !COUNT, Self::tag(class));
            let count = seen & COUNT;
            debug_assert!(count >= cnt);
            let next = if count == cnt { 0 } else { seen - cnt };
            match replace!(state, seen, next, AcqRel) {
                Ok(_) => {
                    if count == cnt {
                        self.release_slab(page, block);
                    } else if count as usize == capacity {
                        self.refresh(page, block);
                    }
                    return;
                }
                Err(new) => seen = new,
            }
        }
    }
    fn release_group_mask(&self, group: usize, bits: u64, n: usize) {
        account(&self.reserved, (n * PAGE).wrapping_neg());
        self.group(group).recycled.store(true, Relaxed);
        let old = self.group(group).pages.fetch_and(!bits, Release);
        debug_assert_eq!(old & bits, bits);
        self.revisit(group, group);
        self.returns.note(
            group * WORD + bits.trailing_zeros() as usize,
            (group + 1) * WORD - bits.leading_zeros() as usize,
        );
    }
    fn free(&self, addr: usize, block: Block) {
        let Block {
            bytes,
            class,
            capacity,
        } = block;
        let page = (addr - self.base) / PAGE;
        if bytes >= PAGE {
            self.release(page, bytes / PAGE);
            return;
        }
        let slot = addr % PAGE / bytes;
        let bit = 1u64 << (slot % WORD);
        // SAFETY: the caller owns one live slot and its pin until the
        // decrement. Release its contents to the next slot claimant.
        let old = unsafe { clear_bits(&(*self.slots.add(page))[slot / WORD], bit) };
        debug_assert_ne!(old & bit, 0);
        let state = &self.group(page / WORD).state[page % WORD];
        let mut seen = state.load(Relaxed);
        loop {
            debug_assert_eq!(seen & !COUNT, Self::tag(class));
            let count = seen & COUNT;
            let next = if count == 1 { 0 } else { seen - 1 };
            match replace!(state, seen, next, AcqRel) {
                Ok(_) => {
                    if count == 1 {
                        self.release_slab(page, block);
                    } else if count as usize == capacity {
                        self.refresh(page, block);
                    }
                    return;
                }
                Err(new) => seen = new,
            }
        }
    }
}

#[cfg(not(test))]
#[path = "scatter.rs"]
mod scatter;
#[cfg(not(test))]
pub(super) use scatter::reserve_stacks;

struct Arena {
    collector: elastic::Collector,
    first: AtomicPtr<Pool>,
    index: index::Index,
    used: AtomicIsize,
    peak: AtomicUsize,
    requests: AtomicU64,
    releases: AtomicU64,
}
impl Arena {
    const fn new() -> Self {
        Self {
            collector: elastic::Collector::new(),
            first: AtomicPtr::new(null_mut()),
            index: index::Index::new(),
            used: AtomicIsize::new(0),
            peak: AtomicUsize::new(0),
            requests: AtomicU64::new(0),
            releases: AtomicU64::new(0),
        }
    }
    // SAFETY: the grant owner serializes donation, independently of all
    // readers. The new grant is exclusive, and never unmapped or replaced.
    unsafe fn add(&self, range: Range<usize>) -> bool {
        unsafe { self.donate(range, false) }
    }
    // SAFETY: same lifetime as add. Only the pristine zero-filled board
    // grant can omit initialization of the cold bitmap pages.
    unsafe fn donate(&self, range: Range<usize>, zeroed: bool) -> bool {
        let first = self.first.load(Acquire);
        let mut next = first;
        while let Some(pool) = unsafe { next.as_ref() } {
            if range.start < pool.end && pool.start < range.end {
                return false;
            }
            next = pool.next;
        }
        let Some(pool) = (unsafe { Pool::attach(range, first, zeroed, 0) }) else {
            return false;
        };
        // Publish direct lookup before an allocator can return these pages.
        // SAFETY: this is the sole donor, and overlapping grants were rejected.
        if unsafe { self.index.insert(pool) }.is_none() {
            return false;
        }
        self.first.store(pool, Release);
        true
    }
    // SAFETY: before the first allocation, the boot owner transfers the
    // launch bytes and a pristine tail. No writer may access the input
    // until the returned handle is dropped. The intervening table pages
    // are never accessed by the allocator.
    unsafe fn boot(&self, start: usize, len: usize, tail: Range<usize>) -> Option<BootInput<'_>> {
        let bytes = tail.start.checked_sub(start)?;
        if !self.first.load(Relaxed).is_null() || !bytes.is_multiple_of(PAGE) || len > bytes {
            return None;
        }
        let pool = unsafe { Pool::attach(start..tail.end, null_mut(), true, bytes / PAGE) }?;
        // SAFETY: exclusive boot grant, indexed before the allocator starts.
        unsafe { self.index.insert(pool) }?;
        self.first.store(pool, Release);
        Some(BootInput {
            start,
            len,
            // SAFETY: the grant remains mapped for the arena's lifetime.
            owner: Some(unsafe { &*pool }),
        })
    }
    fn pools(&self) -> impl Iterator<Item = &Pool> {
        let mut next = self.first.load(Acquire);
        core::iter::from_fn(move || {
            // SAFETY: every link was initialized before release publication.
            let pool = unsafe { next.as_ref() }?;
            next = pool.next;
            Some(pool)
        })
    }
    fn find(&self, addr: usize) -> &Pool {
        self.index.get(addr).expect("outside resident grants")
    }
    fn usage(&self) -> (usize, usize) {
        let (total, reserved) = self.pools().fold((0, 0), |(total, reserved), p| {
            (total + p.pages * PAGE, reserved + p.reserved.load(Relaxed))
        });
        let lent = self.collector.withheld.load(Acquire);
        (total.saturating_sub(lent), reserved.saturating_sub(lent))
    }
    // Per-CPU batches can publish a remote release before the original
    // allocation. Carry the signed balance through zero until both flush.
    // The direct map and all outstanding local batches fit in isize.
    fn adjust(&self, delta: isize) {
        let used = (self.used.fetch_add(delta, Relaxed) + delta).max(0) as usize;
        if delta > 0 && used > self.peak.load(Relaxed) {
            self.peak.fetch_max(used, Relaxed);
        }
    }
    fn prepare(&self) {
        #[cfg(not(test))]
        {
            if super::trames_guest_preemption().disabled() {
                super::finish(0xbad9)
            }
            if self.first.load(Acquire).is_null() {
                // Only the boot CPU can run before publication of its
                // initial grant. Secondary entry requires an online arena.
                if !super::boot_cpu() {
                    super::finish(0xbad9)
                }
                assert!(unsafe { self.donate(super::boot_memory(), super::ZEROED_HEAP) });
            }
        }
    }
    fn flush_accounting(&self, cache: &mut CpuCache) {
        if cache.requests != 0 {
            if PARALLEL_HEAP {
                self.requests.fetch_add(cache.requests, Relaxed);
            } else {
                self.requests.store(
                    self.requests.load(Relaxed).wrapping_add(cache.requests),
                    Relaxed,
                );
            }
            cache.requests = 0;
        }
        if cache.releases != 0 {
            if PARALLEL_HEAP {
                self.releases.fetch_add(cache.releases, Relaxed);
            } else {
                self.releases.store(
                    self.releases.load(Relaxed).wrapping_add(cache.releases),
                    Relaxed,
                );
            }
            cache.releases = 0;
        }
        if cache.used_delta != 0 {
            let delta = cache.used_delta;
            cache.used_delta = 0;
            self.adjust(delta);
        }
    }
    fn drain_frames(&self, frames: &mut Frames, n: usize) {
        let mut cur_pool: Option<&Pool> = None;
        let mut cur_group = 0usize;
        let mut bits = 0u64;
        let mut cnt = 0usize;
        for &addr in &frames.slots[frames.count - n..frames.count] {
            let pool = self.find(addr);
            let page = (addr - pool.base) / PAGE;
            let group = page / WORD;
            let bit = 1u64 << (page % WORD);
            if cur_pool.is_some_and(|p| core::ptr::eq(p, pool)) && cur_group == group {
                bits |= bit;
                cnt += 1;
            } else {
                if let Some(p) = cur_pool {
                    p.release_group_mask(cur_group, bits, cnt);
                }
                cur_pool = Some(pool);
                cur_group = group;
                bits = bit;
                cnt = 1;
            }
        }
        if let Some(p) = cur_pool {
            p.release_group_mask(cur_group, bits, cnt);
        }
        frames.count -= n;
    }
    fn drain_bin(&self, cache: &mut CpuCache, class: usize, limit: u16) {
        let bin = &mut cache.bins[class];
        let mut popped = 0u16;
        let block = CLASS_BLOCKS[class];
        let mut cur_pool: Option<&Pool> = None;
        let mut cur_page = 0usize;
        let mut masks = [0u64; PAGE / MIN / WORD];
        let mut cnt = 0u16;
        while popped < limit {
            let Some(ptr) = (unsafe { bin.pop() }) else {
                break;
            };
            popped += 1;
            let addr = ptr as usize;
            let pool = self.find(addr);
            let page = (addr - pool.base) / PAGE;
            let slot = addr % PAGE / block.bytes;
            if cur_pool.is_some_and(|p| core::ptr::eq(p, pool)) && cur_page == page {
                masks[slot / WORD] |= 1u64 << (slot % WORD);
                cnt += 1;
            } else {
                if let Some(p) = cur_pool {
                    p.free_slab_mask(cur_page, block, &masks, cnt);
                }
                cur_pool = Some(pool);
                cur_page = page;
                masks = [0; PAGE / MIN / WORD];
                masks[slot / WORD] = 1u64 << (slot % WORD);
                cnt = 1;
            }
        }
        if let Some(p) = cur_pool {
            p.free_slab_mask(cur_page, block, &masks, cnt);
        }
    }
    fn drain_cache(&self, cache: &mut CpuCache) {
        let n = cache.frames.count;
        self.drain_frames(&mut cache.frames, n);
        for class in 0..CLASSES {
            let n = cache.bins[class].count;
            if n != 0 {
                self.drain_bin(cache, class, n);
            }
        }
        self.flush_accounting(cache);
    }
    fn alloc_cached(&self, layout: Layout, cache: &mut CpuCache, cpu_hint: usize) -> *mut u8 {
        let block = charge(layout);
        let bytes = block.bytes;
        let addr = if bytes < PAGE {
            let bin = &mut cache.bins[block.class];
            if let Some(ptr) = unsafe { bin.pop() } {
                Some(ptr as usize)
            } else {
                let want = block.capacity.min(usize::from(bin_cap(bytes)) / 2);
                let found = self
                    .pools()
                    .find_map(|pool| pool.slab_batch(block, want, cpu_hint, bin));
                if found.is_some() {
                    found
                } else {
                    self.drain_cache(cache);
                    let bin = &mut cache.bins[block.class];
                    self.pools()
                        .find_map(|pool| pool.slab_batch(block, 1, cpu_hint, bin))
                }
            }
        } else if bytes == PAGE && layout.align() <= PAGE {
            cache
                .frames
                .pop()
                .or_else(|| {
                    self.pools()
                        .find_map(|pool| pool.single_batch(FRAME_BATCH, &mut cache.frames))
                })
                .or_else(|| {
                    self.drain_cache(cache);
                    self.pools()
                        .find_map(|pool| pool.single_batch(1, &mut cache.frames))
                })
        } else {
            let found = self.pools().find_map(|pool| {
                pool.run(bytes / PAGE, layout.align())
                    .map(|page| pool.base + page * PAGE)
            });
            let found = if found.is_some() {
                found
            } else {
                self.drain_cache(cache);
                self.pools().find_map(|pool| {
                    pool.run(bytes / PAGE, layout.align())
                        .map(|page| pool.base + page * PAGE)
                })
            };
            #[cfg(not(test))]
            let found = found.or_else(|| {
                if bytes > PAGE {
                    self.scatter(bytes, layout.align())
                } else {
                    None
                }
            });
            found
        };
        let Some(addr) = addr else { return null_mut() };
        cache.requests += 1;
        cache.used_delta += bytes as isize;
        if cache.used_delta >= ACCOUNT_BATCH {
            self.flush_accounting(cache);
        }
        addr as *mut u8
    }
    fn dealloc_cached(&self, ptr: *mut u8, layout: Layout, cache: &mut CpuCache) {
        let block = charge(layout);
        let bytes = block.bytes;
        cache.releases += 1;
        cache.used_delta -= bytes as isize;
        if cache.used_delta <= -ACCOUNT_BATCH {
            self.flush_accounting(cache);
        }
        if bytes == PAGE && layout.align() <= PAGE {
            if cache.frames.count == FRAME_CAP {
                self.drain_frames(&mut cache.frames, FRAME_CAP / 2);
            }
            cache.frames.push(ptr as usize);
            return;
        }
        if bytes < PAGE {
            let class = block.class;
            let cap = bin_cap(bytes);
            if cache.bins[class].count >= cap {
                self.drain_bin(cache, class, cap / 2);
            }
            unsafe { cache.bins[class].push(ptr) };
            return;
        }
        #[cfg(not(test))]
        if bytes > PAGE && scatter::contains(ptr as usize) {
            self.unmap(ptr as usize, bytes);
            return;
        }
        self.find(ptr as usize).free(ptr as usize, block);
    }
}

/// The only borrow of the launch data is tied to this non-copyable
/// handle. Loading an ELF or importing files must produce owned state.
pub(crate) struct BootInput<'a> {
    start: usize,
    len: usize,
    owner: Option<&'a Pool>,
}
impl BootInput<'_> {
    pub(crate) fn bytes(&self) -> &[u8] {
        // SAFETY: the boot owner holds the complete initialized input.
        unsafe { core::slice::from_raw_parts(self.start as *const u8, self.len) }
    }
}
impl Drop for BootInput<'_> {
    fn drop(&mut self) {
        if let Some(pool) = self.owner {
            let pages = self.len.div_ceil(PAGE);
            pool.returned.store(pages, Release);
            pool.release(0, pages);
        }
    }
}

#[cfg(not(test))]
pub(super) unsafe fn boot_input(
    start: usize,
    len: usize,
    reclaim: bool,
) -> Option<BootInput<'static>> {
    let tail = super::boot_memory();
    if reclaim {
        // SAFETY: the caller transfers the initial grant exactly once.
        unsafe { HEAP.boot(start, len, tail) }
    } else {
        // Older images map the transport read-only, outside the arena.
        (start.checked_add(len)? <= tail.start).then_some(BootInput {
            start,
            len,
            owner: None,
        })
    }
}

// SAFETY: all callers use the original layout, which distinguishes a
// slab slot from a run. Ownership of the old allocation is exclusive
// through resize. Deallocation only schedules physical reclamation.
unsafe impl GlobalAlloc for Arena {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        self.prepare();
        #[cfg(not(test))]
        {
            let cpu = super::trames_guest_cpu();
            // End the cache borrow before requesting any new physical
            // backing. A concurrent donor never blocks a CPU on its I/O.
            let attempt = || {
                // SAFETY: CPU-private, supervisor interrupts masked. Stack
                // faults use raw page claims and cannot touch this cache.
                self.alloc_cached(layout, unsafe { &mut *CACHES[cpu].0.get() }, cpu)
            };
            let ptr = attempt();
            return if ptr.is_null() && growth::shortage(layout.size()) {
                attempt()
            } else {
                ptr
            };
        }
        #[cfg(test)]
        {
            let block = charge(layout);
            let bytes = block.bytes;
            let addr = self.pools().find_map(|pool| {
                if bytes < PAGE {
                    pool.slab(block)
                } else {
                    pool.run(bytes / PAGE, layout.align())
                        .map(|page| pool.base + page * PAGE)
                }
            });
            let Some(addr) = addr else { return null_mut() };
            if PARALLEL_HEAP {
                self.requests.fetch_add(1, Relaxed);
            } else {
                self.requests
                    .store(self.requests.load(Relaxed).wrapping_add(1), Relaxed);
            }
            self.adjust(bytes as isize);
            addr as *mut u8
        }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        self.prepare();
        #[cfg(not(test))]
        {
            let cpu = super::trames_guest_cpu();
            // SAFETY: exclusive per-CPU cache with interrupts masked in supervisor mode.
            let cache = unsafe { &mut *CACHES[cpu].0.get() };
            self.dealloc_cached(ptr, layout, cache);
            return;
        }
        #[cfg(test)]
        {
            let block = charge(layout);
            let bytes = block.bytes;
            self.adjust(-(bytes as isize));
            if PARALLEL_HEAP {
                self.releases.fetch_add(1, Relaxed);
            } else {
                self.releases
                    .store(self.releases.load(Relaxed).wrapping_add(1), Relaxed);
            }
            self.find(ptr as usize).free(ptr as usize, block);
        }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        self.prepare();
        // SAFETY: GlobalAlloc requires a valid replacement layout.
        let next = unsafe { Layout::from_size_align_unchecked(new_size, layout.align()) };
        let (old, new) = (charge(layout).bytes, charge(next).bytes);
        if old == new {
            return ptr;
        }
        #[cfg(not(test))]
        let mapped = old > PAGE && scatter::contains(ptr as usize);
        #[cfg(test)]
        let mapped = false;
        if mapped && new > PAGE && new <= old {
            #[cfg(not(test))]
            if new < old {
                self.unmap(ptr as usize + new, old - new);
                self.adjust(new as isize - old as isize);
            }
            return ptr;
        }
        if !mapped
            && old >= PAGE
            && new >= PAGE
            && self.find(ptr as usize).resize(ptr as usize, old, new)
        {
            self.adjust(new as isize - old as isize);
            return ptr;
        }
        let replacement = unsafe { self.alloc(next) };
        if !replacement.is_null() {
            // SAFETY: disjoint allocations, both live for the whole copy.
            unsafe {
                ptr.copy_to_nonoverlapping(replacement, layout.size().min(new_size));
                self.dealloc(ptr, layout);
            }
        }
        replacement
    }
}

#[cfg(not(test))]
#[cfg_attr(target_arch = "aarch64", link_section = ".arena")]
static HEAP: Arena = Arena::new();

#[cfg(not(test))]
#[allow(dead_code)]
pub fn usage() -> (usize, usize) {
    HEAP.prepare();
    HEAP.usage()
}
#[cfg(not(test))]
#[allow(dead_code)]
pub fn peak() -> usize {
    HEAP.peak.load(Relaxed)
}

#[cfg(arena_probe)]
#[path = "arena_probe.rs"]
pub(crate) mod probe;
#[cfg(test)]
#[path = "arena_tests.rs"]
mod tests;

#[cfg(not(test))]
pub(super) fn reclaim(requested: impl Fn() -> Option<usize>, publish: impl FnOnce(usize)) {
    if let Some(request) = requested() {
        let target = request & !(elastic::BLOCK - 1);
        let held = HEAP.collector.withheld.load(Acquire);
        if target == held {
            return;
        }
        // Only the owner may surrender its cache. A different CPU can still
        // provide the entire collection pass without waiting for this one.
        if target > held {
            objects::flush();
            objects::collect();
            drain_frames();
        }
    }
    HEAP.reclaim(requested, super::return_ram, publish);
}

#[cfg(not(test))]
pub(super) fn drain_local() {
    objects::flush();
    drain_frames();
}

#[cfg(not(test))]
fn drain_frames() {
    let cpu = super::trames_guest_cpu();
    // SAFETY: exclusive per-CPU cache with interrupts masked in supervisor mode.
    let cache = unsafe { &mut *CACHES[cpu].0.get() };
    HEAP.drain_cache(cache);
}

#[cfg(not(test))]
pub(super) fn direct_page(addr: usize) -> usize {
    scatter::backing(addr).unwrap_or(addr)
}

#[cfg(not(test))]
pub(super) fn mapping_stats() -> [usize; 3] {
    scatter::stats()
}

// A terminal capture uses the monitor's contiguous RAM-offset ABI. Preserve
// direct outputs without copying. For a mapped result only, claim a physical
// run after the Session drops its workers and keep it until board shutdown.
#[cfg(not(test))]
pub(super) fn terminal(bytes: &[u8]) -> Option<usize> {
    let address = bytes.as_ptr() as usize;
    if !scatter::contains(address) {
        return Some(address);
    }
    let n = bytes.len().div_ceil(PAGE);
    let dst = HEAP
        .pools()
        .find_map(|pool| pool.run(n, PAGE).map(|page| pool.base + page * PAGE))?;
    // SAFETY: the run is exclusive and still reserved at terminal exit.
    unsafe { (dst as *mut u8).copy_from_nonoverlapping(bytes.as_ptr(), bytes.len()) };
    Some(dst)
}

#[cfg(session_scatter_probe)]
#[path = "scatter_probe.rs"]
pub(super) mod scatter_probe;

#[cfg(not(test))]
mod objects {
    use super::{HEAP, PAGE};
    use core::{
        alloc::{GlobalAlloc, Layout},
        cell::UnsafeCell,
        ptr::{null_mut, NonNull},
    };
    use trames_host::bomalloc_core::{Arena, BufferedLocal, SegmentSource};

    struct Frames;
    // SAFETY: bypass the global allocator. A segment is an exclusively owned
    // aligned kernel virtual run, not necessarily physically contiguous.
    unsafe impl SegmentSource for Frames {
        fn acquire(&self, layout: Layout) -> Option<NonNull<u8>> {
            NonNull::new(unsafe { HEAP.alloc(layout) })
        }
        unsafe fn release(&self, ptr: NonNull<u8>, layout: Layout) {
            unsafe { HEAP.dealloc(ptr.as_ptr(), layout) }
        }
    }
    static OBJECTS: Arena<Frames> = Arena::new(Frames, usize::MAX);
    struct Slot(UnsafeCell<BufferedLocal<'static, Frames>>);
    // SAFETY: normal kernel execution is non-reentrant on a CPU. Supervisor
    // stack growth uses the raw frame path, never a Local or the cache.
    unsafe impl Sync for Slot {}
    static LOCAL: [Slot; super::super::CPUS] =
        [const { Slot(UnsafeCell::new(OBJECTS.local_buffered())) }; super::super::CPUS];
    fn local<T>(action: impl FnOnce(&mut BufferedLocal<'static, Frames>) -> T) -> T {
        let slot = &LOCAL[super::super::trames_guest_cpu()];
        // SAFETY: the borrow ends before the CPU can switch tasks or park.
        action(unsafe { &mut *slot.0.get() })
    }
    pub(super) fn flush() {
        local(|l| l.flush());
    }
    pub(super) fn collect() {
        OBJECTS.collect();
    }
    pub(super) struct Objects;
    #[global_allocator]
    pub(super) static ALLOCATOR: Objects = Objects;
    // A complete file-cache page may come from a Vec<u8> with byte alignment.
    // Keep it in the physical frame pool so unrelated small objects cannot pin
    // a segment full of retired file data. Routing uses the original layout.
    #[inline]
    fn frame(layout: Layout) -> bool {
        layout.align() >= PAGE || layout.size() == PAGE
    }
    // SAFETY: allocation, resize and release select the same owner. A resize
    // crossing the frame boundary transfers exactly the live prefix.
    unsafe impl GlobalAlloc for Objects {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            if frame(layout) {
                return unsafe { HEAP.alloc(layout) };
            }
            local(|l| l.try_alloc(layout)).map_or(null_mut(), NonNull::as_ptr)
        }
        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
            // SAFETY: the GlobalAlloc caller guarantees a valid new layout.
            let next = unsafe { Layout::from_size_align_unchecked(size, layout.align()) };
            match (frame(layout), frame(next)) {
                (true, true) => unsafe { HEAP.realloc(ptr, layout, size) },
                (false, false) => {
                    local(|l| unsafe { l.try_realloc(NonNull::new_unchecked(ptr), layout, size) })
                        .map_or(null_mut(), NonNull::as_ptr)
                }
                _ => {
                    let p = unsafe { self.alloc(next) };
                    if !p.is_null() {
                        // SAFETY: both allocations remain live and disjoint.
                        unsafe {
                            ptr.copy_to_nonoverlapping(p, layout.size().min(size));
                            self.dealloc(ptr, layout);
                        }
                    }
                    p
                }
            }
        }
        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            if frame(layout) {
                return unsafe { HEAP.dealloc(ptr, layout) };
            }
            local(|l| unsafe { l.deallocate(NonNull::new_unchecked(ptr), layout) });
        }
    }
}

// Shared-file runs are claims on independent frame bits, not multi-page
// GlobalAlloc allocations. A short or fragmented grant can use the regular
// single-frame path. In particular never substitute a scatter mapping.
#[cfg(not(test))]
#[unsafe(export_name = "trames_guest_claim_frames")]
fn claim_frames(pages: usize, zero: bool) -> *mut u8 {
    HEAP.prepare();
    let Some(bytes) = pages
        .checked_mul(PAGE)
        .filter(|&n| n != 0 && n <= isize::MAX as usize)
    else {
        return null_mut();
    };
    let Some(addr) = HEAP
        .pools()
        .find_map(|pool| pool.file_frames(pages, zero).map(|i| pool.base + i * PAGE))
    else {
        return null_mut();
    };
    HEAP.requests.fetch_add(pages as u64, Relaxed);
    HEAP.adjust(bytes as isize);
    addr as *mut u8
}

#[cfg(not(test))]
#[unsafe(export_name = "trames_guest_return_frame")]
unsafe fn return_frame(frame: *mut u8) {
    let addr = frame as usize;
    let pool = HEAP.find(addr);
    HEAP.releases.fetch_add(1, Relaxed);
    HEAP.adjust(-(PAGE as isize));
    pool.release_run_frame((addr - pool.base) / PAGE);
}
