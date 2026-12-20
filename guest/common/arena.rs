// SPDX-License-Identifier: GPL-3.0-or-later
//! One resident arena. A grant is published once and stays mapped until
//! shutdown. A CPU may allocate, resize or return memory from any grant.
//! No allocation waits for a CPU to unlock a free list. A suspended CPU
//! can only retain the pages or slots it has already claimed.
#[cfg(session_boot)]
use core::cell::UnsafeCell;
use core::{
    alloc::{GlobalAlloc, Layout},
    mem::size_of,
    ops::Range,
    ptr::null_mut,
    sync::atomic::{
        AtomicPtr, AtomicU16, AtomicU64, AtomicUsize,
        Ordering::{AcqRel, Acquire, Relaxed, Release},
    },
};

// The single-CPU board runs with interrupts masked and never switches
// execution slots inside GlobalAlloc. It can apply the same transitions
// using plain loads and stores. Any board that can start a secondary,
// including all concurrent unit tests, uses the shared operations.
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
    let old = if PARALLEL_HEAP {
        counter.fetch_add(bytes, Relaxed)
    } else {
        let old = counter.load(Relaxed);
        counter.store(old.wrapping_add(bytes), Relaxed);
        old
    };
    old.wrapping_add(bytes)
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
#[cfg(any(session_boot, test))]
const PAGE_CLASS: usize = CLASSES;
#[cfg(any(session_boot, test))]
const CACHE_BINS: usize = CLASSES + 1;
#[cfg(any(session_boot, test))]
const ACCOUNT_BATCH: isize = 64 * 1024;
const WORD: usize = u64::BITS as usize;
const COUNT: u16 = (PAGE / MIN * 2 - 1) as u16;
const _: () = assert!(CLASSES <= (u16::MAX / (COUNT + 1)) as usize);
type Slots = [AtomicU64; PAGE / MIN / WORD];
type Available = [AtomicU64; CLASSES];
#[path = "arena_index.rs"]
mod index;
#[cfg(any(session_boot, test))]
#[path = "ram.rs"]
pub(crate) mod ram;

#[cfg(any(session_boot, test))]
#[derive(Clone, Copy)]
struct Bin {
    head: *mut u8,
    count: u16,
}
#[cfg(any(session_boot, test))]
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

#[cfg(any(session_boot, test))]
#[inline]
const fn bin_cap(bytes: usize) -> u16 {
    if bytes >= PAGE {
        64
    } else {
        let n = 16384 / bytes;
        if n < 8 {
            8
        } else if n > 64 {
            64
        } else {
            n as u16
        }
    }
}

#[cfg(any(session_boot, test))]
#[inline]
const fn bin_refill(block: Block) -> usize {
    if block.bytes >= PAGE {
        16
    } else {
        let half = (bin_cap(block.bytes) / 2) as usize;
        if half > block.capacity {
            block.capacity
        } else if half == 0 {
            1
        } else {
            half
        }
    }
}

#[cfg(any(session_boot, test))]
#[repr(align(128))]
struct CpuCache {
    bins: [Bin; CACHE_BINS],
    requests: u64,
    releases: u64,
    used_delta: isize,
    page_group_hint: usize,
}
#[cfg(any(session_boot, test))]
impl CpuCache {
    const fn new() -> Self {
        Self {
            bins: [Bin::EMPTY; CACHE_BINS],
            requests: 0,
            releases: 0,
            used_delta: 0,
            page_group_hint: usize::MAX,
        }
    }
}

#[cfg(session_boot)]
struct SyncCache(UnsafeCell<CpuCache>);
// SAFETY: Under `session_boot`, `CACHES[cpu]` is accessed exclusively by
// `cpu == super::trames_guest_cpu()` while maskable interrupts are disabled in
// supervisor mode, preventing both cross-CPU sharing and local reentrancy.
#[cfg(session_boot)]
unsafe impl Sync for SyncCache {}

#[cfg(session_boot)]
static CACHES: [SyncCache; super::CPUS] = [const { SyncCache(UnsafeCell::new(CpuCache::new())) }; super::CPUS];

#[cfg(any(session_boot, test))]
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
    #[cfg(any(session_boot, test))]
    prefix: usize,
    #[cfg(any(session_boot, test))]
    returned: AtomicUsize,
    groups: *mut Group,
    summary: *mut Available,
    chunk_summary: *mut Available,
    slots: *mut Slots,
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
                + (chunks + top) * size_of::<Available>();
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
            if !zeroed {
                groups.write_bytes(0, n);
                summary.write_bytes(0, chunks + top);
                // Session RAM arrives zeroed. For later non-pristine grants
                // initialize the whole-page alias counter in the slab bytes.
                #[cfg(any(session_boot, test))]
                slots.write_bytes(0, pages);
            }
            pool.write(Self {
                next,
                start: range.start,
                end: range.end,
                base,
                pages,
                #[cfg(any(session_boot, test))]
                prefix,
                #[cfg(any(session_boot, test))]
                returned: AtomicUsize::new(0),
                groups,
                summary,
                chunk_summary,
                slots,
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
                match replace!(word, live, live | bits, Acquire) {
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
            let old = clear_bits(&self.group(at / WORD).pages, bits);
            debug_assert_eq!(old & bits, bits);
            at = stop;
        }
    }
    fn release(&self, start: usize, n: usize) {
        account(&self.reserved, (n * PAGE).wrapping_neg());
        self.clear(start, start + n);
        // Reuse released multi-page buffers before extending the working set.
        if n > 1 && start < self.extent.load(Relaxed) {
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
        let mut group = cursor.load(Relaxed);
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
                match replace!(word, live, live | (1 << slot), Acquire) {
                    Ok(_) => {
                        if cursor.load(Relaxed) != group {
                            cursor.store(group, Relaxed);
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
            self.claim(end, next).is_ok()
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
    #[cfg(any(session_boot, test))]
    fn single_batch(
        &self,
        want: usize,
        cpu_hint: usize,
        group_hint: &mut usize,
        out: &mut Bin,
    ) -> Option<usize> {
        let cursor = &self.high;
        let groups = self.pages.div_ceil(WORD);
        let mut group = if *group_hint < groups {
            *group_hint
        } else {
            let base = cursor.load(Relaxed);
            if groups > 1 && cpu_hint != 0 {
                (base + groups - ((cpu_hint * 17) % groups)) % groups
            } else {
                base
            }
        };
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
                match replace!(word, live, live | pick, Acquire) {
                    Ok(_) => {
                        *group_hint = if live | pick == valid {
                            group.checked_sub(1).unwrap_or(groups - 1)
                        } else {
                            group
                        };
                        if cpu_hint == 0 && cursor.load(Relaxed) != group {
                            cursor.store(group, Relaxed);
                        }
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
                                // SAFETY: newly claimed exclusive page, PAGE-aligned.
                                unsafe { out.push(addr as *mut u8) };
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
    #[cfg(any(session_boot, test))]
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
    #[cfg(any(session_boot, test))]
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
            let start_w = if top_words > 1 { cpu_hint % top_words } else { 0 };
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
                let bits = if n == WORD {
                    u64::MAX
                } else {
                    (1u64 << n) - 1
                };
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
        #[cfg(any(session_boot, test))]
        if block.capacity < WORD {
            // The first bitmap word doubles as the pin counter on a whole
            // page. Clear the padding bits when the last slab slot goes.
            // SAFETY: state is zero and this CPU still owns the page bit.
            unsafe { (*self.slots.add(page))[0].store(0, Relaxed) };
        }
        self.release(page, 1);
    }

    #[cfg(any(session_boot, test))]
    fn free_slab_mask(&self, page: usize, block: Block, masks: &[u64; PAGE / MIN / WORD], cnt: u16) {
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
    #[cfg(any(session_boot, test))]
    fn release_group_mask(&self, group: usize, bits: u64, n: usize) {
        account(&self.reserved, (n * PAGE).wrapping_neg());
        let old = clear_bits(&self.group(group).pages, bits);
        debug_assert_eq!(old & bits, bits);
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

#[cfg(session_boot)]
#[path = "scatter.rs"]
mod scatter;

struct Arena {
    first: AtomicPtr<Pool>,
    index: index::Index,
    used: AtomicUsize,
    peak: AtomicUsize,
    requests: AtomicU64,
    releases: AtomicU64,
}
impl Arena {
    const fn new() -> Self {
        Self {
            first: AtomicPtr::new(null_mut()),
            index: index::Index::new(),
            used: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
            requests: AtomicU64::new(0),
            releases: AtomicU64::new(0),
        }
    }
    // SAFETY: the boot owner serializes donation, independently of all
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
    #[cfg(any(session_boot, test))]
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
        self.pools().fold((0, 0), |(total, reserved), p| {
            (total + p.pages * PAGE, reserved + p.reserved.load(Relaxed))
        })
    }
    fn increase(&self, bytes: usize) {
        let used = account(&self.used, bytes);
        if used > self.peak.load(Relaxed) {
            if PARALLEL_HEAP {
                self.peak.fetch_max(used, Relaxed);
            } else {
                self.peak.store(used, Relaxed);
            }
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
    #[cfg(any(session_boot, test))]
    fn flush_accounting(&self, cache: &mut CpuCache) {
        if cache.requests != 0 {
            if PARALLEL_HEAP {
                self.requests.fetch_add(cache.requests, Relaxed);
            } else {
                self.requests
                    .store(self.requests.load(Relaxed).wrapping_add(cache.requests), Relaxed);
            }
            cache.requests = 0;
        }
        if cache.releases != 0 {
            if PARALLEL_HEAP {
                self.releases.fetch_add(cache.releases, Relaxed);
            } else {
                self.releases
                    .store(self.releases.load(Relaxed).wrapping_add(cache.releases), Relaxed);
            }
            cache.releases = 0;
        }
        if cache.used_delta != 0 {
            let delta = cache.used_delta;
            cache.used_delta = 0;
            if delta > 0 {
                self.increase(delta as usize);
            } else {
                account(&self.used, delta as usize);
            }
        }
    }
    #[cfg(any(session_boot, test))]
    fn drain_bin(&self, bin: &mut Bin, class: usize, limit: u16) {
        let mut popped = 0u16;
        if class == PAGE_CLASS {
            let mut cur_pool: Option<*const Pool> = None;
            let mut cur_group = 0usize;
            let mut bits = 0u64;
            let mut cnt = 0usize;
            while popped < limit {
                let Some(ptr) = (unsafe { bin.pop() }) else {
                    break;
                };
                popped += 1;
                let addr = ptr as usize;
                let pool = self.find(addr);
                let page = (addr - pool.base) / PAGE;
                let group = page / WORD;
                let bit = 1u64 << (page % WORD);
                if cur_pool == Some(pool as *const Pool) && cur_group == group {
                    bits |= bit;
                    cnt += 1;
                } else {
                    if let Some(p) = cur_pool {
                        // SAFETY: pool pointers live for the arena's lifetime.
                        unsafe { &*p }.release_group_mask(cur_group, bits, cnt);
                    }
                    cur_pool = Some(pool as *const Pool);
                    cur_group = group;
                    bits = bit;
                    cnt = 1;
                }
            }
            if let Some(p) = cur_pool {
                unsafe { &*p }.release_group_mask(cur_group, bits, cnt);
            }
            return;
        }
        let block = CLASS_BLOCKS[class];
        let mut cur_pool: Option<*const Pool> = None;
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
            if cur_pool == Some(pool as *const Pool) && cur_page == page {
                masks[slot / WORD] |= 1u64 << (slot % WORD);
                cnt += 1;
            } else {
                if let Some(p) = cur_pool {
                    unsafe { &*p }.free_slab_mask(cur_page, block, &masks, cnt);
                }
                cur_pool = Some(pool as *const Pool);
                cur_page = page;
                masks = [0; PAGE / MIN / WORD];
                masks[slot / WORD] = 1u64 << (slot % WORD);
                cnt = 1;
            }
        }
        if let Some(p) = cur_pool {
            unsafe { &*p }.free_slab_mask(cur_page, block, &masks, cnt);
        }
    }
    #[cfg(any(session_boot, test))]
    fn drain_cache(&self, cache: &mut CpuCache) {
        for class in 0..CACHE_BINS {
            let n = cache.bins[class].count;
            if n != 0 {
                self.drain_bin(&mut cache.bins[class], class, n);
            }
        }
        self.flush_accounting(cache);
    }
    #[cfg(any(session_boot, test))]
    fn alloc_cached(&self, layout: Layout, cache: &mut CpuCache, cpu_hint: usize) -> *mut u8 {
        let block = charge(layout);
        let bytes = block.bytes;
        let addr = if bytes < PAGE {
            let bin = &mut cache.bins[block.class];
            if let Some(ptr) = unsafe { bin.pop() } {
                Some(ptr as usize)
            } else {
                let want = bin_refill(block);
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
            let bin = &mut cache.bins[PAGE_CLASS];
            if let Some(ptr) = unsafe { bin.pop() } {
                Some(ptr as usize)
            } else {
                let want = bin_refill(block);
                let hint = &mut cache.page_group_hint;
                let found = self
                    .pools()
                    .find_map(|pool| pool.single_batch(want, cpu_hint, hint, bin));
                if found.is_some() {
                    found
                } else {
                    self.drain_cache(cache);
                    let bin = &mut cache.bins[PAGE_CLASS];
                    let hint = &mut cache.page_group_hint;
                    self.pools()
                        .find_map(|pool| pool.single_batch(1, cpu_hint, hint, bin))
                }
            }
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
            #[cfg(session_boot)]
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
    #[cfg(any(session_boot, test))]
    fn dealloc_cached(&self, ptr: *mut u8, layout: Layout, cache: &mut CpuCache) {
        let block = charge(layout);
        let bytes = block.bytes;
        cache.releases += 1;
        cache.used_delta -= bytes as isize;
        if cache.used_delta <= -ACCOUNT_BATCH {
            self.flush_accounting(cache);
        }
        if bytes < PAGE {
            let bin = &mut cache.bins[block.class];
            let cap = bin_cap(bytes);
            if bin.count >= cap {
                self.drain_bin(bin, block.class, cap / 2);
            }
            unsafe { bin.push(ptr) };
            return;
        }
        if bytes == PAGE && layout.align() <= PAGE {
            let bin = &mut cache.bins[PAGE_CLASS];
            let cap = bin_cap(PAGE);
            if bin.count >= cap {
                self.drain_bin(bin, PAGE_CLASS, cap / 2);
            }
            unsafe { bin.push(ptr) };
            return;
        }
        #[cfg(session_boot)]
        if bytes > PAGE && scatter::contains(ptr as usize) {
            self.unmap(ptr as usize, bytes);
            return;
        }
        self.find(ptr as usize).free(ptr as usize, block);
    }
}

/// The only borrow of the launch data is tied to this non-copyable
/// handle. Loading an ELF or importing files must produce owned state.
#[cfg(any(session_boot, test))]
pub(crate) struct BootInput<'a> {
    start: usize,
    len: usize,
    owner: Option<&'a Pool>,
}
#[cfg(any(session_boot, test))]
impl BootInput<'_> {
    pub(crate) fn bytes(&self) -> &[u8] {
        // SAFETY: the boot owner holds the complete initialized input.
        unsafe { core::slice::from_raw_parts(self.start as *const u8, self.len) }
    }
}
#[cfg(any(session_boot, test))]
impl Drop for BootInput<'_> {
    fn drop(&mut self) {
        if let Some(pool) = self.owner {
            let pages = self.len.div_ceil(PAGE);
            pool.returned.store(pages, Release);
            pool.release(0, pages);
        }
    }
}

#[cfg(session_boot)]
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
// through resize. No operation waits on a host facility or another CPU.
unsafe impl GlobalAlloc for Arena {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        self.prepare();
        #[cfg(session_boot)]
        {
            let cpu = super::trames_guest_cpu();
            // SAFETY: exclusive per-CPU cache with interrupts masked in supervisor mode.
            let cache = unsafe { &mut *CACHES[cpu].0.get() };
            return self.alloc_cached(layout, cache, cpu);
        }
        #[cfg(not(session_boot))]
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
            self.increase(bytes);
            addr as *mut u8
        }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        self.prepare();
        #[cfg(session_boot)]
        {
            let cpu = super::trames_guest_cpu();
            // SAFETY: exclusive per-CPU cache with interrupts masked in supervisor mode.
            let cache = unsafe { &mut *CACHES[cpu].0.get() };
            self.dealloc_cached(ptr, layout, cache);
            return;
        }
        #[cfg(not(session_boot))]
        {
            let block = charge(layout);
            let bytes = block.bytes;
            account(&self.used, bytes.wrapping_neg());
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
        #[cfg(session_boot)]
        let mapped = old > PAGE && scatter::contains(ptr as usize);
        #[cfg(not(session_boot))]
        let mapped = false;
        if mapped && new > PAGE && new <= old {
            #[cfg(session_boot)]
            if new < old {
                self.unmap(ptr as usize + new, old - new);
                account(&self.used, new.wrapping_sub(old));
            }
            return ptr;
        }
        if !mapped
            && old >= PAGE
            && new >= PAGE
            && self.find(ptr as usize).resize(ptr as usize, old, new)
        {
            if new > old {
                self.increase(new - old);
            } else if old > new {
                account(&self.used, new.wrapping_sub(old));
            }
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
#[global_allocator]
#[cfg_attr(target_arch = "aarch64", link_section = ".arena")]
static HEAP: Arena = Arena::new();

#[cfg(not(test))]
#[allow(dead_code)]
pub unsafe fn extend(range: Range<usize>) {
    HEAP.prepare();
    // SAFETY: the platform serializes fresh donations.
    assert!(unsafe { HEAP.add(range) });
}
#[cfg(not(test))]
#[allow(dead_code)]
pub fn usage() -> (usize, usize) {
    HEAP.prepare();
    HEAP.usage()
}
#[cfg(not(test))]
#[allow(dead_code)]
pub fn metadata_room() -> usize {
    let (capacity, reserved) = usage();
    capacity - reserved
}
#[cfg(not(test))]
#[allow(dead_code)]
pub fn peak() -> usize {
    HEAP.peak.load(Relaxed)
}

#[cfg(not(test))]
#[allow(dead_code)]
pub fn report() {
    let requests = HEAP.requests.load(Relaxed);
    let releases = HEAP.releases.load(Relaxed);
    if HEAP.used.load(Relaxed) != 0 || HEAP.usage().1 != 0 || requests != releases {
        super::finish(0xbadb)
    }
    // SAFETY: legacy monitor's permanently mapped result page, after join.
    unsafe {
        (0xa000 as *mut [u64; 3]).write_volatile([requests, releases, peak() as u64]);
    }
}
#[cfg(arena_probe)]
#[path = "arena_probe.rs"]
pub(crate) mod probe;
#[cfg(test)]
#[path = "arena_tests.rs"]
mod tests;

#[cfg(session_boot)]
pub(super) fn drain_local() {
    let cpu = super::trames_guest_cpu();
    // SAFETY: exclusive per-CPU cache with interrupts masked in supervisor mode.
    let cache = unsafe { &mut *CACHES[cpu].0.get() };
    HEAP.drain_cache(cache);
}

#[cfg(session_boot)]
pub(super) fn direct_page(addr: usize) -> usize {
    scatter::backing(addr).unwrap_or(addr)
}

#[cfg(session_boot)]
pub(super) fn mapping_stats() -> [usize; 3] {
    scatter::stats()
}

// A terminal capture uses the monitor's contiguous RAM-offset ABI. Preserve
// direct outputs without copying. For a mapped result only, claim a physical
// run after the Session drops its workers and keep it until board shutdown.
#[cfg(session_boot)]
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
