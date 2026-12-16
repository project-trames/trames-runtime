// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;

struct Grant(*mut u8, Layout);
impl Grant {
    fn new(size: usize) -> Self {
        let layout = Layout::from_size_align(size, PAGE).unwrap();
        let p = unsafe { std::alloc::alloc(layout) };
        assert!(!p.is_null());
        // A returned grant need not contain zero bytes.
        unsafe { p.write_bytes(0xa5, size) }
        Self(p, layout)
    }
    fn range(&self) -> Range<usize> {
        let base = self.0 as usize;
        base..base + self.1.size()
    }
}
impl Drop for Grant {
    fn drop(&mut self) {
        unsafe { std::alloc::dealloc(self.0, self.1) }
    }
}
fn attach(heap: &Arena, grant: &Grant) -> usize {
    heap.with(|h| unsafe {
        assert!(h.add(grant.range()));
        h.usage().0
    })
}
fn empty(heap: &Arena) {
    heap.with(|h| {
        assert_eq!(h.used, 0);
        assert_eq!(h.requests, h.releases);
        assert_eq!(h.usage().1, 0);
        let mut p = h.first;
        while let Some(current) = p {
            let pool = unsafe { current.as_ref() };
            assert_eq!(pool.used, 0);
            assert_eq!(pool.heads[bin(pool.pages)], 0);
            assert_eq!(pool.node(0).free, pool.pages);
            assert_eq!(pool.node(pool.pages - 1).free, pool.pages);
            assert_eq!(pool.heads.iter().filter(|&&i| i != NONE).count(), 1);
            p = pool.next;
        }
    })
}
#[test]
fn donated_ranges_and_invalid_grants() {
    let (a, b) = (Grant::new(256 << 10), Grant::new(1 << 20));
    let heap = Arena::new();
    let n = attach(&heap, &a);
    let big = Layout::from_size_align(n, PAGE).unwrap();
    unsafe {
        let p = heap.alloc(big);
        assert!(!p.is_null());
        p.write_bytes(91, n);
        assert!(heap.alloc(big).is_null());
        heap.with(|h| {
            for invalid in [
                0..0,
                a.range(),
                a.range().start + PAGE..a.range().end,
                b.range().start + 1..b.range().end,
                b.range().start..b.range().start + PAGE,
            ] {
                assert!(!h.add(invalid));
            }
        });
        attach(&heap, &b);
        let q = heap.alloc(big);
        assert!(!q.is_null());
        assert!(b.range().contains(&(q as usize)));
        assert!(core::slice::from_raw_parts(p, n).iter().all(|&v| v == 91));
        heap.dealloc(p, big);
        heap.dealloc(q, big);
    }
    empty(&heap);
}

#[test]
fn all_classes_exhaust_fragment_and_coalesce() {
    let grant = Grant::new(1 << 20);
    let heap = Arena::new();
    let cap = attach(&heap, &grant);
    for k in 4..=16 {
        let size = 1 << k;
        let layout = Layout::from_size_align(size, 16).unwrap();
        let mut slots = Vec::new();
        unsafe {
            loop {
                let p = heap.alloc(layout);
                if p.is_null() {
                    break;
                }
                slots.push(p);
            }
            assert_eq!(slots.len(), cap / size);
            for p in slots.iter().step_by(2) {
                heap.dealloc(*p, layout);
            }
            assert!(heap
                .alloc(Layout::from_size_align(size * 2, 16).unwrap())
                .is_null());
            for p in slots.iter().skip(1).step_by(2) {
                heap.dealloc(*p, layout);
            }
        }
        empty(&heap);
    }
}

#[test]
fn page_frames_use_tail_and_coalesce_with_growing_buffers() {
    let grant = Grant::new(4 << 20);
    let heap = Arena::new();
    let cap = attach(&heap, &grant);
    let page = Layout::from_size_align(PAGE, PAGE).unwrap();
    let vector = Layout::from_size_align(PAGE, 8).unwrap();
    unsafe {
        let a = heap.alloc(vector);
        let b = heap.alloc(page);
        assert_eq!(b as usize, grant.range().end - PAGE);
        assert_eq!(heap.realloc(a, vector, cap - PAGE), a);
        heap.dealloc(b, page);
        let almost = Layout::from_size_align(cap - PAGE, 8).unwrap();
        assert_eq!(heap.realloc(a, almost, cap), a);
        heap.dealloc(a, Layout::from_size_align(cap, 8).unwrap());
    }
    empty(&heap)
}

#[test]
fn unpartitioned_large_extents_and_absolute_alignment() {
    let grant = Grant::new(64 << 20);
    let heap = Arena::new();
    let cap = attach(&heap, &grant);
    let layout = Layout::from_size_align(45 << 20, 2 << 20).unwrap();
    unsafe {
        let p = heap.alloc(layout);
        assert!(!p.is_null());
        assert_eq!(p as usize % layout.align(), 0);
        let aligned = Layout::from_size_align(65536, 65536).unwrap();
        let mut slots = Vec::new();
        for _ in 0..128 {
            let p = heap.alloc(aligned);
            assert!(!p.is_null());
            assert_eq!(p as usize % 65536, 0);
            slots.push(p);
        }
        heap.dealloc(p, layout);
        for p in slots.into_iter().rev() {
            heap.dealloc(p, aligned);
        }
        let full = Layout::from_size_align(cap, PAGE).unwrap();
        let p = heap.alloc(full);
        assert!(!p.is_null());
        heap.dealloc(p, full);
    }
    empty(&heap);
}

#[test]
fn resize_in_place_move_and_failure() {
    let grant = Grant::new(4 << 20);
    let heap = Arena::new();
    let cap = attach(&heap, &grant);
    let layout = |n| Layout::from_size_align(n, 128).unwrap();
    unsafe {
        let p = heap.alloc(layout(PAGE));
        p.write_bytes(17, PAGE);
        assert_eq!(heap.realloc(p, layout(PAGE), cap), p);
        assert_eq!(heap.realloc(p, layout(cap), PAGE), p);
        let q = heap.alloc(layout(PAGE));
        q.write_bytes(23, PAGE);
        assert!(heap.realloc(p, layout(PAGE), cap).is_null());
        let new = heap.realloc(p, layout(PAGE), 5 * PAGE);
        assert!(!new.is_null() && p != new);
        assert!(core::slice::from_raw_parts(new, PAGE)
            .iter()
            .all(|&n| n == 17));
        let small = heap.realloc(new, layout(5 * PAGE), 256);
        assert!(!small.is_null() && small != new);
        assert!(core::slice::from_raw_parts(small, 256)
            .iter()
            .all(|&n| n == 17));
        assert!(core::slice::from_raw_parts(q, PAGE)
            .iter()
            .all(|&n| n == 23));
        heap.dealloc(small, layout(256));
        heap.dealloc(q, layout(PAGE));
    }
    empty(&heap);
}

#[test]
fn mixed_alignment_reuse_keeps_live_bytes() {
    let grant = Grant::new(4 << 20);
    let heap = Arena::new();
    attach(&heap, &grant);
    let mut live = Vec::new();
    let mut seed = 0x614b123u32;
    unsafe {
        for _ in 0..30000 {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            let layout =
                Layout::from_size_align((seed as usize % 13000) + 1, 1 << ((seed >> 16) % 17))
                    .unwrap();
            let p = heap.alloc(layout);
            if !p.is_null() {
                assert_eq!(p as usize % layout.align(), 0);
                p.write_bytes(seed as u8, layout.size());
                live.push((p, layout, seed as u8));
            }
            if p.is_null() || seed & 3 == 0 {
                let (p, layout, tag) = live.swap_remove(seed as usize % live.len());
                assert!(core::slice::from_raw_parts(p, layout.size())
                    .iter()
                    .all(|&v| v == tag));
                heap.dealloc(p, layout);
            }
        }
        for (p, layout, _) in live {
            heap.dealloc(p, layout);
        }
    }
    empty(&heap);
}
