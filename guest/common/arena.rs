// SPDX-License-Identifier: GPL-3.0-or-later
//! One resident heap for supervisor allocations. Each donated range owns
//! its page descriptors. Slabs and contiguous allocations compete for the
//! same pages, and an empty slab immediately rejoins the free runs.
use core::{
    alloc::{GlobalAlloc, Layout},
    cell::UnsafeCell,
    mem::size_of,
    ops::Range,
    ptr::{null_mut, NonNull},
};

const PAGE: usize = 4096;
const MIN: usize = 16;
const CLASSES: usize = (PAGE / MIN).ilog2() as usize;
const BINS: usize = usize::BITS as usize - PAGE.ilog2() as usize;
const NONE: usize = usize::MAX;

#[derive(Clone, Copy)]
struct Node {
    next: usize,
    prev: usize,
    // Free runs store the length at both ends. Allocations store zero
    // at both ends. Interior descriptors are never inspected.
    free: usize,
    slots: [u64; PAGE / MIN / 64],
}
impl Node {
    const EMPTY: Self = Self {
        next: NONE,
        prev: NONE,
        free: 0,
        slots: [0; PAGE / MIN / 64],
    };
}

struct Pool {
    next: Option<NonNull<Pool>>,
    start: usize,
    end: usize,
    base: usize,
    pages: usize,
    nodes: NonNull<Node>,
    heads: [usize; BINS + CLASSES],
    reserved: usize,
    used: usize,
}
fn bin(pages: usize) -> usize {
    pages.ilog2() as usize
}
fn charge(layout: Layout) -> usize {
    let n = layout.size().max(MIN);
    if n <= PAGE / 2 && layout.align() <= PAGE / 2 {
        n.max(layout.align()).next_power_of_two()
    } else {
        n.next_multiple_of(PAGE)
    }
}

impl Pool {
    // SAFETY: exclusive page-aligned resident memory. Metadata precedes all
    // payloads and is never borrowed as part of a returned allocation.
    unsafe fn attach(range: Range<usize>, next: Option<NonNull<Pool>>) -> Option<NonNull<Self>> {
        if range.start == 0 || !range.start.is_multiple_of(PAGE) || !range.end.is_multiple_of(PAGE)
        {
            return None;
        }
        let bytes = range.end.checked_sub(range.start)?;
        let pages = bytes.checked_sub(size_of::<Self>())? / (PAGE + size_of::<Node>());
        if pages == 0 || bytes > isize::MAX as usize {
            return None;
        }
        let mut pool = NonNull::new(range.start as *mut Self)?;
        let nodes = NonNull::new((range.start + size_of::<Self>()) as *mut Node)?;
        const _: () = assert!(core::mem::align_of::<Pool>() >= core::mem::align_of::<Node>());
        unsafe {
            pool.as_ptr().write(Self {
                next,
                start: range.start,
                end: range.end,
                base: range.end - pages * PAGE,
                pages,
                nodes,
                heads: [NONE; BINS + CLASSES],
                reserved: 0,
                used: 0,
            });
            pool.as_mut().insert_run(0, pages);
        }
        Some(pool)
    }
    fn ptr(&self, i: usize) -> *mut Node {
        debug_assert!(i < self.pages);
        // SAFETY: one descriptor per page, allocated by attach.
        unsafe { self.nodes.as_ptr().add(i) }
    }
    fn node(&self, i: usize) -> &Node {
        // SAFETY: only a live slab or an initialized boundary is read.
        unsafe { &*self.ptr(i) }
    }
    fn node_mut(&mut self, i: usize) -> &mut Node {
        // SAFETY: exclusive heap operation on a live descriptor.
        unsafe { &mut *self.ptr(i) }
    }
    fn set(&mut self, i: usize, value: Node) {
        // SAFETY: initialize before the descriptor becomes a boundary.
        unsafe { self.ptr(i).write(value) }
    }
    fn link(&mut self, list: usize, i: usize) {
        let head = self.heads[list];
        self.node_mut(i).next = head;
        self.node_mut(i).prev = NONE;
        if head != NONE {
            self.node_mut(head).prev = i;
        }
        self.heads[list] = i;
    }
    fn unlink(&mut self, list: usize, i: usize) {
        let Node { next, prev, .. } = *self.node(i);
        if prev == NONE {
            self.heads[list] = next;
        } else {
            self.node_mut(prev).next = next;
        }
        if next != NONE {
            self.node_mut(next).prev = prev;
        }
    }
    fn insert_run(&mut self, i: usize, n: usize) {
        let value = Node {
            free: n,
            ..Node::EMPTY
        };
        self.set(i, value);
        if n > 1 {
            self.set(i + n - 1, value);
        }
        self.link(bin(n), i);
    }
    fn carve(&mut self, i: usize, start: usize, n: usize) {
        let length = self.node(i).free;
        self.unlink(bin(length), i);
        if start > i {
            self.insert_run(i, start - i);
        }
        if start + n < i + length {
            self.insert_run(start + n, i + length - start - n);
        }
        self.set(start, Node::EMPTY);
        if n > 1 {
            self.set(start + n - 1, Node::EMPTY);
        }
        self.reserved += n * PAGE;
    }
    fn take(&mut self, n: usize, align: usize, frame: bool) -> Option<usize> {
        for list in bin(n)..BINS {
            let mut i = self.heads[list];
            while i != NONE {
                // Keep hardware frames at the opposite edge from objects
                // that grow via realloc. No pages are reserved for either.
                if frame {
                    let last = i + self.node(i).free - 1;
                    self.carve(i, last, 1);
                    return Some(last);
                }
                let addr = (self.base + i * PAGE).checked_next_multiple_of(align)?;
                let start = (addr - self.base) / PAGE;
                let node = self.node(i);
                if start + n <= i + node.free {
                    self.carve(i, start, n);
                    return Some(start);
                }
                i = node.next;
            }
        }
        None
    }
    fn release(&mut self, mut i: usize, mut n: usize) {
        self.reserved -= n * PAGE;
        if i != 0 {
            let left = self.node(i - 1).free;
            if left != 0 {
                i -= left;
                self.unlink(bin(left), i);
                n += left;
            }
        }
        if i + n < self.pages {
            let right = self.node(i + n).free;
            if right != 0 {
                self.unlink(bin(right), i + n);
                n += right;
            }
        }
        self.insert_run(i, n);
    }
    fn slab(&mut self, bytes: usize) -> Option<usize> {
        let list = BINS + bin(bytes / MIN);
        let mut i = self.heads[list];
        if i == NONE {
            i = self.take(1, PAGE, false)?;
            self.link(list, i);
        }
        let capacity = PAGE / bytes;
        let slots = &mut self.node_mut(i).slots;
        // Occupied bits. At most four words, independent of grant size.
        let mut word = 0;
        while slots[word] == u64::MAX {
            word += 1;
        }
        let bit = slots[word].trailing_ones() as usize;
        slots[word] |= 1 << bit;
        let index = word * 64 + bit;
        debug_assert!(index < capacity);
        if slots.iter().map(|m| m.count_ones() as usize).sum::<usize>() == capacity {
            self.unlink(list, i);
        }
        Some(i * PAGE + index * bytes)
    }
    fn alloc(&mut self, bytes: usize, align: usize) -> Option<usize> {
        let offset = if bytes < PAGE {
            self.slab(bytes)?
        } else {
            self.take(
                bytes / PAGE,
                align.max(PAGE),
                bytes == PAGE && align == PAGE,
            )? * PAGE
        };
        self.used += bytes;
        Some(self.base + offset)
    }
    fn free(&mut self, addr: usize, bytes: usize) {
        let i = (addr - self.base) / PAGE;
        self.used -= bytes;
        if bytes >= PAGE {
            self.release(i, bytes / PAGE);
            return;
        }
        let list = BINS + bin(bytes / MIN);
        let index = addr % PAGE / bytes;
        let slots = &mut self.node_mut(i).slots;
        let bit = 1u64 << (index % 64);
        debug_assert_ne!(slots[index / 64] & bit, 0);
        slots[index / 64] &= !bit;
        let left = slots.iter().map(|m| m.count_ones() as usize).sum::<usize>();
        if left == 0 {
            self.unlink(list, i);
            self.release(i, 1);
        } else if left + 1 == PAGE / bytes {
            self.link(list, i);
        }
    }
    fn resize(&mut self, addr: usize, old: usize, new: usize) -> bool {
        if old == new {
            return true;
        }
        if old < PAGE || new < PAGE {
            return false;
        }
        let i = (addr - self.base) / PAGE;
        let end = i + old / PAGE;
        if new > old {
            let extra = (new - old) / PAGE;
            if end == self.pages || self.node(end).free < extra {
                return false;
            }
            self.carve(end, end, extra);
        } else {
            self.set(i + new / PAGE - 1, Node::EMPTY);
            self.release(i + new / PAGE, (old - new) / PAGE);
        }
        self.used = self.used - old + new;
        true
    }
}

#[derive(Default)]
struct Heap {
    first: Option<NonNull<Pool>>,
    used: usize,
    peak: usize,
    requests: u64,
    releases: u64,
}
impl Heap {
    unsafe fn add(&mut self, range: Range<usize>) -> bool {
        let mut entry = self.first;
        while let Some(pool) = entry {
            // SAFETY: linked metadata stays resident until removed.
            let pool = unsafe { pool.as_ref() };
            if range.start < pool.end && pool.start < range.end {
                return false;
            }
            entry = pool.next;
        }
        let Some(pool) = (unsafe { Pool::attach(range, self.first) }) else {
            return false;
        };
        self.first = Some(pool);
        true
    }
    fn find(&mut self, addr: usize) -> &mut Pool {
        let mut entry = self.first;
        while let Some(mut pool) = entry {
            // SAFETY: the heap uniquely owns all linked allocation metadata.
            let pool = unsafe { pool.as_mut() };
            if (pool.base..pool.end).contains(&addr) {
                return pool;
            }
            entry = pool.next;
        }
        panic!("allocation outside resident grants")
    }
    fn alloc(&mut self, layout: Layout) -> *mut u8 {
        let bytes = charge(layout);
        let mut entry = self.first;
        while let Some(mut pool) = entry {
            // SAFETY: one allocator operation on the boot CPU.
            let pool = unsafe { pool.as_mut() };
            if let Some(addr) = pool.alloc(bytes, layout.align()) {
                self.requests += 1;
                self.used += bytes;
                self.peak = self.peak.max(self.used);
                return addr as *mut u8;
            }
            entry = pool.next;
        }
        null_mut()
    }
    fn free(&mut self, addr: usize, layout: Layout) {
        let bytes = charge(layout);
        self.find(addr).free(addr, bytes);
        self.used -= bytes;
        self.releases += 1;
    }
    fn usage(&self) -> (usize, usize) {
        let mut capacity = 0;
        let mut reserved = 0;
        let mut entry = self.first;
        while let Some(pool) = entry {
            // SAFETY: stable metadata for the duration of this query.
            let pool = unsafe { pool.as_ref() };
            capacity += pool.pages * PAGE;
            reserved += pool.reserved;
            entry = pool.next;
        }
        (capacity, reserved)
    }
}

struct Arena(UnsafeCell<Heap>);
impl Arena {
    const fn new() -> Self {
        Self(UnsafeCell::new(Heap {
            first: None,
            used: 0,
            peak: 0,
            requests: 0,
            releases: 0,
        }))
    }
    fn with<T>(&self, f: impl FnOnce(&mut Heap) -> T) -> T {
        #[cfg(not(test))]
        if !super::boot_cpu() || super::PREEMPT.disabled() {
            super::finish(0xbad9)
        }
        // SAFETY: interrupts masked. Operations never allocate, fault, call
        // the host or schedule. Tests use independent, non-Sync instances.
        let heap = unsafe { &mut *self.0.get() };
        #[cfg(not(test))]
        if heap.first.is_none() {
            // SAFETY: board-supplied exclusive, writable supervisor interval.
            assert!(unsafe { heap.add(super::boot_memory()) });
        }
        f(heap)
    }
}
#[cfg(not(test))]
unsafe impl Sync for Arena {}

// SAFETY: each live run or slab slot is disjoint. Pool::take honors
// alignment in absolute addresses, including alignments larger than a page.
unsafe impl GlobalAlloc for Arena {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        self.with(|heap| heap.alloc(layout))
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        self.with(|heap| heap.free(ptr as usize, layout))
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: GlobalAlloc requires a valid replacement layout.
        let next = unsafe { Layout::from_size_align_unchecked(new_size, layout.align()) };
        let (old, new) = (charge(layout), charge(next));
        let replacement = self.with(|heap| {
            if heap.find(ptr as usize).resize(ptr as usize, old, new) {
                heap.used = heap.used - old + new;
                heap.peak = heap.peak.max(heap.used);
                ptr
            } else {
                heap.alloc(next)
            }
        });
        if replacement != ptr && !replacement.is_null() {
            // SAFETY: both disjoint allocations stay live through the copy.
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
    // SAFETY: caller donates fresh, permanent supervisor RAM.
    HEAP.with(|heap| assert!(unsafe { heap.add(range) }))
}

#[cfg(not(test))]
#[allow(dead_code)]
pub fn usage() -> (usize, usize) {
    HEAP.with(|heap| heap.usage())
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
    HEAP.with(|heap| heap.peak)
}

#[cfg(not(test))]
#[allow(dead_code)]
pub fn report() {
    HEAP.with(|heap| {
        if heap.used != 0 || heap.usage().1 != 0 || heap.requests != heap.releases {
            super::finish(0xbadb)
        }
        // SAFETY: legacy monitor's permanently mapped result page.
        unsafe {
            (0xa000 as *mut [u64; 3]).write_volatile([
                heap.requests,
                heap.releases,
                heap.peak as u64,
            ]);
        }
    })
}

#[cfg(test)]
#[path = "arena_tests.rs"]
mod tests;
