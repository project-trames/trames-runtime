// SPDX-License-Identifier: GPL-3.0-or-later
//! Resident boot heap, owned by the boot vCPU. Free links stay outside
//! allocations. No list scan or allocation is needed to return a block.
use core::{
    alloc::{GlobalAlloc, Layout},
    cell::UnsafeCell,
    ptr::null_mut,
};

const UNIT: usize = 16;
const TOP: usize = 13;
const COUNT: usize = 1 << TOP;
const CAPACITY: usize = UNIT * COUNT;
const END: u16 = u16::MAX;

#[derive(Clone, Copy)]
struct Link {
    order: u8,
    prev: u16,
    next: u16,
}

impl Link {
    const INACTIVE: Self = Self {
        order: u8::MAX,
        prev: END,
        next: END,
    };
}

// Optional pre-mapped extension. A bitmap keeps large queues and the
// immutable root index from fragmenting the resident small-object heap.
const BLOCK: usize = 65536;
#[derive(Default)]
struct Blocks {
    base: usize,
    free: u32,
    all: u32,
}
impl Blocks {
    fn claim(&mut self) -> *mut u8 {
        if self.free == 0 {
            return null_mut();
        }
        let i = self.free.trailing_zeros();
        self.free &= !(1 << i);
        (self.base + i as usize * BLOCK) as *mut u8
    }
    fn release(&mut self, addr: usize) {
        let i = (addr - self.base) / BLOCK;
        let bit = 1u32 << i;
        assert!(self.all & bit != 0 && self.free & bit == 0);
        self.free |= bit;
    }
}

// Multi-page vectors (poll buffers, epoll interests, table snapshots).
// A bit denotes one buddy-pool-sized extent. Keep each allocation within
// one row so release is constant time even for large snapshots.
const ROW: usize = 64 * CAPACITY;
struct Extents {
    base: usize,
    used: [u64; 5],
}
impl Extents {
    fn claim(&mut self, n: usize) -> *mut u8 {
        if self.base == 0 || !(1..=64).contains(&n) {
            return null_mut();
        }
        let mask = u64::MAX >> (64 - n);
        for (i, row) in self.used.iter_mut().enumerate() {
            let mut start = row.trailing_ones() as usize;
            while start + n <= 64 {
                let bits = mask << start;
                let occupied = bits & *row;
                if occupied == 0 {
                    *row |= bits;
                    return (self.base + i * ROW + start * CAPACITY) as *mut u8;
                }
                start = 64 - occupied.leading_zeros() as usize;
            }
        }
        null_mut()
    }
    fn release(&mut self, addr: usize, n: usize) {
        let offset = addr - self.base;
        let row = &mut self.used[offset / ROW];
        let bits = (u64::MAX >> (64 - n)) << (offset % ROW / CAPACITY);
        assert_eq!(*row & bits, bits);
        *row &= !bits;
    }
    fn bytes(&self) -> usize {
        self.used
            .iter()
            .map(|r| r.count_ones() as usize)
            .sum::<usize>()
            * CAPACITY
    }
}

// Additional small-object pools live entirely inside the donated
// supervisor region. Keep allocator metadata out of packet payloads.
const STRIDE: usize = BLOCK + CAPACITY;
const _: () = assert!(core::mem::size_of::<Buddy>() <= BLOCK);
struct Buddy {
    pools: core::ops::Range<usize>,
    initialized: usize,
    hint: usize,
    extents: Extents,
    blocks: Blocks,
    heads: [u16; TOP + 1],
    links: [Link; COUNT],
    used: usize,
    peak: usize,
    requests: u64,
    releases: u64,
}

impl Buddy {
    const fn new() -> Self {
        let mut heap = Self {
            pools: 0..0,
            initialized: 0,
            hint: 0,
            extents: Extents {
                base: 0,
                used: [0; 5],
            },
            blocks: Blocks {
                base: 0,
                free: 0,
                all: 0,
            },
            heads: [END; TOP + 1],
            links: [Link::INACTIVE; COUNT],
            used: 0,
            peak: 0,
            requests: 0,
            releases: 0,
        };
        heap.heads[TOP] = 0;
        heap.links[0].order = TOP as u8;
        heap
    }

    fn insert(&mut self, index: usize, order: usize) {
        let next = self.heads[order];
        self.links[index] = Link {
            order: order as u8,
            prev: END,
            next,
        };
        if next != END {
            self.links[next as usize].prev = index as u16;
        }
        self.heads[order] = index as u16;
    }

    fn remove(&mut self, index: usize) {
        let Link { order, prev, next } = core::mem::replace(&mut self.links[index], Link::INACTIVE);
        if prev == END {
            self.heads[order as usize] = next;
        } else {
            self.links[prev as usize].next = next;
        }
        if next != END {
            self.links[next as usize].prev = prev;
        }
    }

    fn order(layout: Layout) -> usize {
        let bytes = layout.size().max(layout.align()).max(UNIT);
        bytes.next_power_of_two().ilog2() as usize - UNIT.ilog2() as usize
    }

    fn claim(&mut self, layout: Layout) -> Option<usize> {
        if layout.size() > CAPACITY || layout.align() > 4096 {
            return None;
        }
        let want = Self::order(layout);
        let mut order = (want..=TOP).find(|&n| self.heads[n] != END)?;
        let index = self.heads[order] as usize;
        self.remove(index);
        while order > want {
            order -= 1;
            self.insert(index + (1 << order), order);
        }
        self.requests = self.requests.wrapping_add(1);
        self.used += UNIT << want;
        self.peak = self.peak.max(self.used);
        Some(index * UNIT)
    }

    fn release(&mut self, offset: usize, layout: Layout) {
        let mut index = offset / UNIT;
        let mut order = Self::order(layout);
        self.releases = self.releases.wrapping_add(1);
        self.used -= UNIT << order;
        while order < TOP {
            let peer = index ^ (1 << order);
            if self.links[peer].order as usize != order {
                break;
            }
            self.remove(peer);
            index = index.min(peer);
            order += 1;
        }
        self.insert(index, order);
    }

    fn empty(&self) -> bool {
        self.blocks.free == self.blocks.all
            && self.extents.bytes() == 0
            && self.heads[TOP] == 0
            && self.used == 0
            && self.requests == self.releases
    }
}

#[repr(C, align(4096))]
struct Arena {
    #[cfg(any(test, not(target_arch = "aarch64")))]
    bytes: UnsafeCell<[u8; CAPACITY]>,
    state: UnsafeCell<Buddy>,
}

impl Arena {
    const fn new() -> Self {
        Self {
            #[cfg(any(test, not(target_arch = "aarch64")))]
            bytes: UnsafeCell::new([0; CAPACITY]),
            state: UnsafeCell::new(Buddy::new()),
        }
    }

    fn base(&self) -> *mut u8 {
        // The AArch64 packer reserves a separate zeroed, EL1-only
        // window after the user ELF image. Keep the first stack guard
        // independent of the size of the resident allocation payload.
        #[cfg(all(not(test), target_arch = "aarch64"))]
        {
            const _: () = assert!(CAPACITY == 0x20000);
            super::BOOT_ARENA as *mut u8
        }
        #[cfg(any(test, not(target_arch = "aarch64")))]
        self.bytes.get().cast()
    }
}

// SAFETY: the boot CPU is the sole allocator. Entry masks interrupts and
// allocator data is resident. No fault, callback, or task switch can reenter
// a metadata update. The host unit tests use independent, non-Sync arenas.
#[cfg(not(test))]
unsafe impl Sync for Arena {}

// SAFETY: claim returns disjoint power-of-two blocks. The backing begins
// at page alignment and each offset is a multiple of its block size.
unsafe impl GlobalAlloc for Arena {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        #[cfg(not(test))]
        check_gate();
        // SAFETY: exclusive CPU ownership, no live borrow of the backing.
        let state = unsafe { &mut *self.state.get() };
        if state.blocks.all != 0
            && layout.size() > BLOCK / 2
            && layout.size() <= BLOCK
            && layout.align() <= BLOCK
        {
            let p = state.blocks.claim();
            if !p.is_null() {
                state.used += BLOCK;
                state.peak = state.peak.max(state.used);
                state.requests += 1;
                return p;
            }
            // Exhaustion of the large-block cache is not exhaustion of
            // the heap. dealloc identifies the owning pool by address.
        }
        if layout.align() > 4096 {
            return null_mut();
        }
        if layout.size() > CAPACITY {
            let n = layout.size().div_ceil(CAPACITY);
            let p = state.extents.claim(n);
            if !p.is_null() {
                state.used += CAPACITY * n;
                state.peak = state.peak.max(state.used);
                state.requests += 1;
            }
            return p;
        }
        match state.claim(layout) {
            // SAFETY: offset designates a newly reserved block in bytes.
            Some(offset) => unsafe { self.base().add(offset) },
            None => {
                // Search live pools first. Touch a fresh pool only on demand.
                let next = (state.initialized < state.pools.end).then_some(state.initialized);
                for base in (state.hint..state.initialized)
                    .step_by(STRIDE)
                    .chain((state.pools.start..state.hint).step_by(STRIDE))
                    .chain(next)
                {
                    // SAFETY: donated memory is exclusive and zero is valid
                    // for all Buddy fields. Initialize in place off-stack.
                    let pool = unsafe { &mut *(base as *mut Buddy) };
                    if base == state.initialized {
                        pool.heads.fill(END);
                        pool.links.fill(Link::INACTIVE);
                        pool.insert(0, TOP);
                        state.initialized += STRIDE;
                    }
                    if let Some(offset) = pool.claim(layout) {
                        state.hint = base;
                        state.used += UNIT << Buddy::order(layout);
                        state.peak = state.peak.max(state.used);
                        state.requests += 1;
                        return (base + BLOCK + offset) as *mut u8;
                    }
                }
                null_mut()
            }
        }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        #[cfg(not(test))]
        check_gate();
        // SAFETY: GlobalAlloc requires the original live pointer and layout.
        let state = unsafe { &mut *self.state.get() };
        if layout.size() > CAPACITY {
            let n = layout.size().div_ceil(CAPACITY);
            state.extents.release(ptr as usize, n);
            state.used -= CAPACITY * n;
            state.releases += 1;
        } else if (ptr as usize).wrapping_sub(self.base() as usize) < CAPACITY {
            state.release(ptr as usize - self.base() as usize, layout)
        } else if state.pools.contains(&(ptr as usize)) {
            let base = state.pools.start + (ptr as usize - state.pools.start) / STRIDE * STRIDE;
            // SAFETY: original layout and pool are identified by the live pointer.
            let pool = unsafe { &mut *(base as *mut Buddy) };
            pool.release(ptr as usize - base - BLOCK, layout);
            state.used -= UNIT << Buddy::order(layout);
            state.releases += 1;
        } else {
            state.blocks.release(ptr as usize);
            state.used -= BLOCK;
            state.releases += 1;
        }
    }
}

#[cfg(not(test))]
#[global_allocator]
// Keep the boot allocator metadata in its own EL1 RW/XN window.
#[cfg_attr(target_arch = "aarch64", link_section = ".arena")]
static HEAP: Arena = Arena::new();

/// SAFETY: range is fresh zeroed memory, exclusively donated to this
/// arena. Zero is valid for all Buddy fields. Initialize in place to avoid
/// placing the free list on a vCPU stack.
#[allow(dead_code)] // Fixed-memory fixtures do not donate pages.
unsafe fn donate(state: &mut Buddy, start: usize, end: usize) {
    assert!(
        start != 0
            && start.is_multiple_of(BLOCK)
            && end > start
            && state.empty()
            && state.pools.is_empty()
    );
    let end = start + (end - start) / STRIDE * STRIDE;
    state.hint = start;
    state.initialized = start;
    state.pools = start..end;
}

/// SAFETY: the boot CPU donates this exclusive, aligned supervisor
/// range for the rest of the VM lifetime, before any allocation.
#[cfg(not(test))]
#[allow(dead_code)]
pub unsafe fn extend(
    base: usize,
    end: usize,
    pools: core::ops::Range<usize>,
    large: core::ops::Range<usize>,
) {
    assert!(base != 0 && base.is_multiple_of(BLOCK) && end > base && end.is_multiple_of(BLOCK));
    let n = (end - base) / BLOCK;
    assert!(n <= 32);
    let all = u32::MAX >> (32 - n);
    let state = unsafe { &mut *HEAP.state.get() };
    assert!(state.empty() && state.blocks.all == 0);
    unsafe { donate(state, pools.start, pools.end) };
    if !large.is_empty() {
        assert!(
            large.start >= pools.end && large.start >= end && large.start.is_multiple_of(CAPACITY)
        );
        assert_eq!(large.len(), state.extents.used.len() * ROW);
        state.extents.base = large.start;
    }
    state.blocks = Blocks {
        base,
        all,
        free: all,
    };
}

#[cfg(not(test))]
#[allow(dead_code)]
pub fn boot_range() -> core::ops::Range<usize> {
    let start = HEAP.base() as usize;
    start..start + CAPACITY
}

#[cfg(not(test))]
fn check_gate() {
    if !super::boot_cpu() || super::PREEMPT.disabled() {
        super::finish(0xbad9)
    }
}

/// Allocatable payload bytes and allocator charges, including the
/// original arena, the block pool and optional large extents.
#[cfg(all(target_arch = "aarch64", not(test)))]
pub fn usage() -> (usize, usize) {
    check_gate();
    // SAFETY: read scalars on the sole dynamic CPU outside allocation.
    let s = unsafe { &*HEAP.state.get() };
    let large = if s.extents.base == 0 {
        0
    } else {
        s.extents.used.len() * ROW
    };
    let total = CAPACITY * (1 + s.pools.len() / STRIDE)
        + s.blocks.all.count_ones() as usize * BLOCK
        + large;
    (total, s.used)
}

/// Remaining small-allocation budget on the boot CPU. The separate
/// fixed-size 64 KiB pool cannot satisfy ordinary metadata allocations.
#[cfg(all(target_arch = "aarch64", not(test)))]
pub fn metadata_room() -> usize {
    check_gate();
    // SAFETY: the boot CPU is the sole heap owner. No allocation or
    // scheduling occurs while reading this snapshot.
    let state = unsafe { &*HEAP.state.get() };
    let blocks = (state.blocks.all ^ state.blocks.free).count_ones() as usize;
    let capacity = CAPACITY * (1 + state.pools.len() / STRIDE);
    // Leave one buddy pool's worth for syscall and transfer state.
    capacity.saturating_sub(state.used - blocks * BLOCK - state.extents.bytes() + CAPACITY)
}

#[cfg(not(test))]
pub fn report() {
    // SAFETY: called after dropping the final boot objects. This CPU owns
    // the heap and the reserved supervisor-only result page until the final exit.
    unsafe {
        let state = &*HEAP.state.get();
        if !state.empty() {
            super::finish(0xbadb)
        }
        (0xa000 as *mut [u64; 3]).write_volatile([
            state.requests,
            state.releases,
            state.peak as u64,
        ]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn full_block_cache_falls_back_to_aligned_buddies() {
        let heap = Arena::new();
        let layout = Layout::from_size_align(BLOCK, 4096).unwrap();
        let aligned = Layout::from_size_align(BLOCK, BLOCK).unwrap();
        // SAFETY: the single block outlives every allocation here.
        unsafe {
            let first = std::alloc::alloc_zeroed(aligned);
            assert!(!first.is_null());
            (*heap.state.get()).blocks = Blocks {
                base: first as usize,
                all: 1,
                free: 1,
            };
            assert_eq!(heap.alloc(aligned), first);
            assert!(heap.alloc(aligned).is_null());
            let a = heap.alloc(layout);
            let b = heap.alloc(layout);
            assert!(!a.is_null() && !b.is_null() && a != b);
            assert!(heap.alloc(layout).is_null());
            heap.dealloc(b, layout);
            heap.dealloc(first, aligned);
            assert_eq!(heap.alloc(layout), first);
            heap.dealloc(first, layout);
            heap.dealloc(a, layout);
            assert!((*heap.state.get()).empty());
            std::alloc::dealloc(first, aligned);
        }
    }
    #[test]
    fn donated_pools_reuse_and_return_to_empty() {
        let heap = Arena::new();
        let area = Layout::from_size_align(2 * STRIDE, BLOCK).unwrap();
        let layout = Layout::from_size_align(CAPACITY / 2, 4096).unwrap();
        // SAFETY: isolated zero-filled pools outlive all allocations.
        unsafe {
            let start = std::alloc::alloc_zeroed(area) as usize;
            donate(&mut *heap.state.get(), start, start + 2 * STRIDE);
            let mut slots = [null_mut(); 6];
            for (i, p) in slots.iter_mut().enumerate() {
                *p = heap.alloc(layout);
                assert!(!p.is_null());
                p.write_bytes(i as u8, layout.size());
            }
            assert!(heap.alloc(layout).is_null());
            for i in [3, 0, 2, 4, 1, 5] {
                assert_eq!(slots[i].read(), i as u8);
                heap.dealloc(slots[i], layout);
            }
            assert!((*heap.state.get()).empty());
            for base in (start..start + 2 * STRIDE).step_by(STRIDE) {
                assert!((*(base as *const Buddy)).empty())
            }
            std::alloc::dealloc(start as *mut u8, area);
        }
    }
    #[test]
    fn sparse_pools_and_contiguous_extents() {
        let heap = Arena::new();
        let area = Layout::from_size_align(5 * ROW + 2 * CAPACITY, CAPACITY).unwrap();
        unsafe {
            let start = std::alloc::alloc_zeroed(area) as usize;
            assert_ne!(start, 0);
            donate(&mut *heap.state.get(), start, start + STRIDE);
            (*heap.state.get()).extents.base = start + 2 * BLOCK + CAPACITY;
            let unit = Layout::from_size_align(CAPACITY + 1, 4096).unwrap();
            let full = Layout::from_size_align(ROW, 4096).unwrap();
            let first = heap.alloc(unit);
            let second = heap.alloc(unit);
            assert_eq!(second as usize, first as usize + 2 * CAPACITY);
            let mut rows = [null_mut(); 4];
            for p in &mut rows {
                *p = heap.alloc(full);
                assert!(!p.is_null());
            }
            assert!(heap.alloc(full).is_null());
            heap.dealloc(first, unit);
            assert_eq!(heap.alloc(unit), first);
            heap.dealloc(first, unit);
            heap.dealloc(second, unit);
            for p in rows {
                heap.dealloc(p, full);
            }
            assert_eq!((*heap.state.get()).initialized, start);
            assert!((*heap.state.get()).empty());
            std::alloc::dealloc(start as *mut u8, area);
        }
    }
    #[test]
    fn large_blocks_reuse_freed_slots() {
        let mut blocks = Blocks {
            base: BLOCK,
            free: 7,
            all: 7,
        };
        assert_eq!(blocks.claim() as usize, BLOCK);
        let second = blocks.claim();
        assert_eq!(blocks.claim() as usize, 3 * BLOCK);
        assert!(blocks.claim().is_null());
        blocks.release(second as usize);
        assert_eq!(blocks.claim(), second);
    }
    #[test]
    fn exhaust_fragment_and_coalesce() {
        let mut heap = Buddy::new();
        let small = Layout::from_size_align(1, 1).unwrap();
        let big = Layout::from_size_align(CAPACITY, 4096).unwrap();
        let mut offsets = Vec::new();
        while let Some(i) = heap.claim(small) {
            offsets.push(i);
        }
        assert_eq!(offsets.len(), COUNT);
        for &offset in offsets.iter().step_by(2) {
            heap.release(offset, small);
        }
        assert!(heap
            .claim(Layout::from_size_align(17, 1).unwrap())
            .is_none());
        for &offset in offsets.iter().skip(1).step_by(2) {
            heap.release(offset, small);
        }
        assert!(heap.empty());
        assert_eq!(heap.claim(big), Some(0));
        heap.release(0, big);
        assert!(heap.empty());
    }

    #[test]
    fn mixed_alignment_reuse_keeps_live_bytes() {
        let heap = Arena::new();
        let mut live = Vec::new();
        let mut seed = 0x614b123u32;
        // SAFETY: only successful allocations enter live. Check initialized
        // bytes and deallocate exactly once with their original layout.
        unsafe {
            for _ in 0..20000 {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                let layout =
                    Layout::from_size_align((seed as usize % 3000) + 1, 1 << ((seed >> 16) % 13))
                        .unwrap();
                let p = heap.alloc(layout);
                if !p.is_null() {
                    assert_eq!(p as usize % layout.align(), 0);
                    p.write_bytes(seed as u8, layout.size());
                    live.push((p, layout, seed as u8));
                }
                if p.is_null() || seed & 3 == 0 {
                    let (p, layout, tag) = live.swap_remove((seed as usize) % live.len());
                    assert!(core::slice::from_raw_parts(p, layout.size())
                        .iter()
                        .all(|&b| b == tag));
                    heap.dealloc(p, layout);
                }
            }
            for (p, layout, _) in live {
                heap.dealloc(p, layout);
            }
            assert!((*heap.state.get()).empty());
            assert!(heap
                .alloc(Layout::from_size_align(1, 8192).unwrap())
                .is_null());
            assert!(heap
                .alloc(Layout::from_size_align(CAPACITY + 1, 8).unwrap())
                .is_null());
        }
    }
}
