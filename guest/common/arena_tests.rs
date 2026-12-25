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
    assert!(unsafe { heap.add(grant.range()) });
    heap.usage().0
}
fn empty(heap: &Arena) {
    assert_eq!(heap.used.load(Relaxed), 0);
    assert_eq!(heap.requests.load(Relaxed), heap.releases.load(Relaxed));
    let mut directories = 0;
    for pool in heap.pools() {
        for index in 0..pool.pages.div_ceil(WORD) {
            let group = pool.group(index);
            let mut kept = 0;
            for (bit, state) in group.state.iter().enumerate() {
                match state.load(Relaxed) {
                    index::DIRECTORY => {
                        let va = pool.base + (index * WORD + bit) * PAGE;
                        assert!(heap.frame_at(va).is_none());
                        kept |= 1 << bit;
                        directories += PAGE;
                    }
                    other => assert_eq!(other, 0),
                }
            }
            assert_eq!(group.pages.load(Relaxed), kept);
            for class in 0..CLASSES {
                assert_eq!(group.partial[class].load(Relaxed), 0);
                assert_eq!(pool.summary(index / WORD, class).load(Relaxed), 0);
            }
        }
    }
    assert_eq!(heap.usage().1, directories);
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
        {
            for invalid in [
                0..0,
                a.range(),
                a.range().start + PAGE..a.range().end,
                b.range().start + 1..b.range().end,
                b.range().start..b.range().start + PAGE,
            ] {
                assert!(!heap.add(invalid));
            }
        }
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
fn every_alignment_preserves_maximum_slab_occupancy() {
    for align in (0..=16).map(|shift| 1usize << shift) {
        for size in 1..=PAGE * 2 {
            let layout = Layout::from_size_align(size, align).unwrap();
            let block = charge(layout);
            let padded = size.next_multiple_of(align.max(MIN));
            assert!(block.bytes >= size);
            if padded <= PAGE / 2 {
                assert_eq!(block.bytes % align, 0);
                assert_eq!(block.capacity, PAGE / padded);
                assert_eq!(block.capacity, PAGE / block.bytes);
                assert_eq!(class_layout(block.class).size(), block.bytes);
            } else {
                assert_eq!(block.bytes, size.next_multiple_of(PAGE));
                assert_eq!(block.capacity, 0);
            }
        }
    }
}

#[test]
fn every_slab_fills_reuses_and_releases_a_single_page() {
    let grant = Grant::new(PAGE * 2);
    let heap = Arena::new();
    assert_eq!(attach(&heap, &grant), PAGE);
    for class in 0..CLASSES {
        let layout = class_layout(class);
        let count = PAGE / layout.size();
        let base = grant.range().end - PAGE;
        let mut pointers = Vec::new();
        unsafe {
            for i in 0..count {
                let p = heap.alloc(layout);
                assert_eq!(p as usize, base + i * layout.size());
                p.write_bytes(i as u8, layout.size());
                pointers.push(p);
            }
            assert!(heap.alloc(layout).is_null());
            assert_eq!(heap.used.load(Relaxed), (count * layout.size()) as isize);
            for i in (0..count).step_by(2) {
                heap.dealloc(pointers[i], layout);
            }
            for i in (0..count).step_by(2) {
                let p = heap.alloc(layout);
                assert_eq!(p, pointers[i]);
                p.write_bytes(i as u8, layout.size());
                pointers[i] = p;
            }
            for (i, p) in pointers.into_iter().enumerate().rev() {
                assert!(core::slice::from_raw_parts(p, layout.size())
                    .iter()
                    .all(|&b| b == i as u8));
                heap.dealloc(p, layout);
            }
        }
        empty(&heap);
    }
}

#[test]
fn powers_of_two_exhaust_fragment_and_coalesce() {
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

// Force an incomplete cross-word claim with a live frame in the middle.
// The first words must be returned without releasing anyone else's page.
#[test]
fn rollback_cannot_release_other_owners_or_break_a_large_alignment() {
    let grant = Grant::new(32 << 20);
    let heap = Arena::new();
    let total = attach(&heap, &grant);
    let pool = heap.pools().next().unwrap();
    for i in [63, 64, 65, 127, 128, 129, 4095, 4096, 4097] {
        pool.claim(i, i + 1).unwrap();
        assert_eq!(pool.claim(2, i + 2), Err(i));
        assert_eq!(pool.reserved.load(Relaxed), PAGE);
        assert_eq!(pool.group(i / WORD).pages.load(Relaxed), 1 << (i % WORD));
        pool.release(i, 1);
        empty(&heap);
    }
    let big = Layout::from_size_align(total, PAGE).unwrap();
    unsafe {
        let p = heap.alloc(big);
        assert!(!p.is_null());
        heap.dealloc(p, big);
    }
    empty(&heap);
}

#[test]
fn remote_last_free_retypes_a_slab_without_a_stale_pin() {
    let grant = Grant::new(PAGE * 2);
    let heap = Arena::new();
    assert_eq!(attach(&heap, &grant), PAGE);
    let mut class = 0;
    let pool = heap.pools().next().unwrap();
    for _ in 0..128 {
        let layout = class_layout(class);
        unsafe {
            let p = heap.alloc(layout);
            let old = p as usize;
            assert!(!p.is_null());
            let index = pool.group(0).partial[class].load(Acquire);
            assert_eq!(index, 1);
            std::thread::scope(|scope| {
                let heap = &heap;
                scope.spawn(move || heap.dealloc(old as *mut u8, layout));
            });
            let next = (class + 1) % CLASSES;
            let new = class_layout(next);
            let q = heap.alloc(new);
            assert_eq!(p, q);
            assert_eq!(pool.pin_slot(0, charge(layout)), None);
            heap.dealloc(q, new);
            class = next;
        }
    }
    empty(&heap);
}

#[test]
fn concurrent_reuse_cross_cpu_resize_and_grant_publication() {
    const CPUS: usize = 8;
    const ITEMS: usize = 96;
    const ROUNDS: usize = 180;
    let initial = Grant::new(8 << 20);
    let extra = Grant::new(24 << 20);
    let heap = Arena::new();
    attach(&heap, &initial);
    let donated = extra.range();
    let slots: Vec<_> = (0..CPUS * ITEMS)
        .map(|_| AtomicPtr::<u8>::new(null_mut()))
        .collect();
    let barrier = std::sync::Barrier::new(CPUS);
    fn layout(cpu: usize, round: usize, item: usize) -> Layout {
        let seed = cpu * 107 + round * 109 + item * 13;
        let (bytes, align) = match item % 16 {
            13 => (PAGE, PAGE),
            14 => (PAGE * 2 + seed % 173, 1 << (seed % 17)),
            15 => (PAGE * 5 + 100, 8),
            _ => (1 + seed % class_layout(round % CLASSES).size(), 16),
        };
        Layout::from_size_align(bytes, align).unwrap()
    }
    std::thread::scope(|scope| {
        for cpu in 0..CPUS {
            let (heap, slots, barrier) = (&heap, &slots, &barrier);
            let donated = donated.clone();
            scope.spawn(move || unsafe {
                for round in 0..ROUNDS {
                    for item in 0..ITEMS {
                        if cpu == 0 && round == 1 && item == ITEMS / 2 {
                            assert!(heap.add(donated.clone()));
                        }
                        let l = layout(cpu, round, item);
                        let p = heap.alloc(l);
                        assert!(!p.is_null() && (p as usize).is_multiple_of(l.align()));
                        p.write_bytes((cpu * 11 + item + round) as u8, l.size());
                        slots[cpu * ITEMS + item].store(p, Relaxed);
                    }
                    barrier.wait();
                    let src = (cpu + round % (CPUS - 1) + 1) % CPUS;
                    for item in 0..ITEMS {
                        let l = layout(src, round, item);
                        let p = slots[src * ITEMS + item].swap(null_mut(), Relaxed);
                        let tag = (src * 11 + item + round) as u8;
                        assert!(core::slice::from_raw_parts(p, l.size())
                            .iter()
                            .all(|&v| v == tag));
                        let len = if item % 2 == 0 {
                            l.size() * 2 + 1
                        } else {
                            l.size().div_ceil(2)
                        };
                        let q = heap.realloc(p, l, len);
                        assert!(!q.is_null() && (q as usize).is_multiple_of(l.align()));
                        assert!(core::slice::from_raw_parts(q, len.min(l.size()))
                            .iter()
                            .all(|&v| v == tag));
                        heap.dealloc(q, Layout::from_size_align(len, l.align()).unwrap());
                    }
                    barrier.wait();
                }
            });
        }
    });
    empty(&heap);
}

#[test]
fn unrelated_allocations_progress_while_a_peer_owns_an_unfinished_run() {
    let grant = Grant::new(2 << 20);
    let heap = Arena::new();
    attach(&heap, &grant);
    let pool = heap.pools().next().unwrap();
    pool.claim(0, WORD * 2).unwrap();
    std::thread::scope(|s| {
        s.spawn(|| unsafe {
            let layout = Layout::from_size_align(PAGE * 3, PAGE).unwrap();
            let ptr = heap.alloc(layout);
            assert!(ptr as usize >= pool.base + WORD * 2 * PAGE);
            heap.dealloc(ptr, layout);
        });
    });
    pool.release(0, WORD * 2);
    empty(&heap);
}

#[test]
fn launch_exclusive_until_drop_then_coalesces_with_tail() {
    let grant = Grant::new(2 << 20);
    let heap = Arena::new();
    let range = grant.range();
    let prefix = (WORD + 3) * PAGE;
    let tail = range.start + prefix..range.end;
    unsafe {
        (tail.start as *mut u8).write_bytes(0, tail.len());
        let input = heap.boot(range.start, prefix - 13, tail.clone()).unwrap();
        let (capacity, pinned) = heap.usage();
        assert_eq!(pinned, prefix);
        let all = Layout::from_size_align(capacity, PAGE).unwrap();
        assert!(heap.alloc(all).is_null());
        let rest = Layout::from_size_align(capacity - prefix, PAGE).unwrap();
        let p = heap.alloc(rest);
        assert_eq!(p as usize, tail.start);
        p.write_bytes(0x11, rest.size());
        assert_eq!(input.bytes(), vec![0xa5; prefix - 13]);
        heap.dealloc(p, rest);
        drop(input);
        let p = heap.alloc(all);
        assert_eq!(p as usize, range.start);
        p.write_bytes(0x22, capacity);
        heap.dealloc(p, all);
    }
    empty(&heap);
}

#[test]
fn launch_never_releases_boot_tables_or_overlaps_metadata() {
    let grant = Grant::new(2 << 20);
    let heap = Arena::new();
    let range = grant.range();
    let tail = range.start + PAGE * 3..range.end;
    unsafe {
        assert!(heap
            .boot(range.start, 1, range.end - PAGE..range.end)
            .is_none());
        assert!(heap.boot(range.start, 4 * PAGE, tail.clone()).is_none());
        assert!(core::slice::from_raw_parts(grant.0, range.len())
            .iter()
            .all(|&b| b == 0xa5));
        (tail.start as *mut u8).write_bytes(0, tail.len());
        let image = heap.boot(range.start, PAGE + 1, tail.clone()).unwrap();
        assert!(heap.frame_at(range.start).is_none());
        assert!(heap.frame_at(range.start + PAGE).is_none());
        assert!(heap.frame_at(tail.start - PAGE).is_none());
        drop(image);
        assert!(heap.frame_at(tail.start - PAGE).is_none());
        assert_eq!(heap.usage().1, PAGE);
        let frame = Layout::from_size_align(PAGE, PAGE).unwrap();
        let mut pages = Vec::new();
        loop {
            let p = heap.alloc_zeroed(frame);
            if p.is_null() {
                break;
            }
            assert_ne!(p as usize, tail.start - PAGE);
            assert_eq!(heap.frame_at(p as usize).unwrap().direct(), p as usize);
            assert!(core::slice::from_raw_parts(p, PAGE).iter().all(|&b| b == 0));
            pages.push(p);
        }
        assert_eq!((pages.len() + 1) * PAGE, heap.usage().0);
        assert_eq!(heap.frame_at(range.start).unwrap().direct(), range.start);
        assert!(heap.frame_at(tail.start - PAGE).is_none());
        assert!(heap.frame_at(range.end - PAGE).is_none());
        assert!(
            core::slice::from_raw_parts((tail.start - PAGE) as *const u8, PAGE)
                .iter()
                .all(|&b| b == 0xa5)
        );
        for p in pages {
            heap.dealloc(p, frame);
        }
    }
}

#[test]
fn frame_refill_remote_free_and_drain_leave_payload_untouched() {
    let grant = Grant::new(2 << 20);
    let heap = Arena::new();
    attach(&heap, &grant);
    let page = Layout::from_size_align(PAGE, PAGE).unwrap();
    let mut local = CpuCache::new();
    let mut remote = CpuCache::new();
    let mut frames = Vec::new();
    for tag in 0..(FRAME_CAP + FRAME_BATCH + 1) {
        let p = heap.alloc_cached(page, &mut local, 0);
        assert!(!p.is_null());
        // The grant is filled with 0xa5. Even speculative refills must not
        // have materialized a free list in frames we never handed out.
        unsafe {
            assert_eq!(
                p.cast::<usize>().read(),
                usize::from_ne_bytes([0xa5; size_of::<usize>()])
            );
            p.cast::<usize>().write(tag);
        }
        frames.push(p);
    }
    for &p in &frames {
        heap.dealloc_cached(p, page, &mut remote);
    }
    assert_eq!(
        heap.alloc_cached(page, &mut remote, 1),
        *frames.last().unwrap()
    );
    heap.dealloc_cached(*frames.last().unwrap(), page, &mut remote);
    heap.drain_cache(&mut remote);
    heap.drain_cache(&mut local);
    empty(&heap);
    // The underlying Grant is still live, with no concurrent users.
    for (tag, p) in frames.into_iter().enumerate() {
        assert_eq!(unsafe { p.cast::<usize>().read() }, tag);
    }
}

#[test]
fn cpu_cache_slab_page_drain_and_oom_reclaim() {
    let grant = Grant::new(256 << 10);
    let heap = Arena::new();
    let cap = attach(&heap, &grant);
    let mut cache = CpuCache::new();
    for class in 0..CLASSES {
        let layout = class_layout(class);
        let mut ptrs = Vec::new();
        for i in 0..80usize {
            let p = heap.alloc_cached(layout, &mut cache, 0);
            if p.is_null() {
                break;
            }
            assert_eq!(p as usize % layout.align(), 0);
            unsafe { p.write_bytes((i ^ class) as u8, layout.size()) };
            ptrs.push((p, (i ^ class) as u8));
        }
        assert!(!ptrs.is_empty());
        for (p, tag) in ptrs {
            unsafe {
                assert!(core::slice::from_raw_parts(p, layout.size())
                    .iter()
                    .all(|&b| b == tag));
            }
            heap.dealloc_cached(p, layout, &mut cache);
        }
    }
    // Single 4 KiB pages cached and then reclaimed automatically on full-grant alloc.
    let page = Layout::from_size_align(PAGE, PAGE).unwrap();
    let mut pages = Vec::new();
    for i in 0..48usize {
        let p = heap.alloc_cached(page, &mut cache, 0);
        if p.is_null() {
            break;
        }
        unsafe { p.write_bytes(i as u8, PAGE) };
        pages.push((p, i as u8));
    }
    for (p, tag) in pages {
        unsafe {
            assert!(core::slice::from_raw_parts(p, PAGE)
                .iter()
                .all(|&b| b == tag));
        }
        heap.dealloc_cached(p, page, &mut cache);
    }
    // Cache holds slabs/pages; requesting the entire grant triggers drain_cache + succeeds.
    let full = Layout::from_size_align(cap, PAGE).unwrap();
    let p = heap.alloc_cached(full, &mut cache, 0);
    assert!(!p.is_null());
    heap.dealloc_cached(p, full, &mut cache);
    heap.drain_cache(&mut cache);
    empty(&heap);
}

#[test]
fn cpu_cache_concurrent_cross_cpu_handoff() {
    let grant = Grant::new(8 << 20);
    let heap = Arena::new();
    attach(&heap, &grant);
    let workers = 4usize;
    let handoff: Vec<std::sync::Mutex<Vec<(usize, Layout, u8)>>> = (0..workers)
        .map(|_| std::sync::Mutex::new(Vec::new()))
        .collect();
    std::thread::scope(|scope| {
        for cpu in 0..workers {
            let heap = &heap;
            let handoff = &handoff;
            scope.spawn(move || {
                let mut cache = CpuCache::new();
                let mut seed = (cpu as u64 + 1).wrapping_mul(0x9e3779b97f4a7c15);
                let mut local = Vec::new();
                for round in 0..4000usize {
                    seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                    let size = match (seed >> 32) % 6 {
                        0 => 16,
                        1 => 48,
                        2 => 128,
                        3 => 512,
                        4 => 2048,
                        _ => PAGE,
                    };
                    let align = if size == PAGE { PAGE } else { 16 };
                    let layout = Layout::from_size_align(size, align).unwrap();
                    let p = heap.alloc_cached(layout, &mut cache, cpu);
                    assert!(!p.is_null());
                    let tag = ((round ^ cpu) & 0xff) as u8;
                    unsafe { p.write_bytes(tag, size) };
                    if round % 3 == 0 {
                        let peer = (cpu + 1) % workers;
                        handoff[peer]
                            .lock()
                            .unwrap()
                            .push((p as usize, layout, tag));
                    } else {
                        local.push((p, layout, tag));
                    }
                    if local.len() > 32 {
                        let (q, ql, qtag) = local.swap_remove((seed as usize) % local.len());
                        unsafe {
                            assert!(core::slice::from_raw_parts(q, ql.size())
                                .iter()
                                .all(|&b| b == qtag));
                        }
                        heap.dealloc_cached(q, ql, &mut cache);
                    }
                    if round % 4 == 0 {
                        let batch: Vec<_> = {
                            let mut g = handoff[cpu].lock().unwrap();
                            core::mem::take(&mut *g)
                        };
                        for (addr, ql, qtag) in batch {
                            let q = addr as *mut u8;
                            unsafe {
                                assert!(core::slice::from_raw_parts(q, ql.size())
                                    .iter()
                                    .all(|&b| b == qtag));
                            }
                            heap.dealloc_cached(q, ql, &mut cache);
                        }
                    }
                }
                for (q, ql, qtag) in local {
                    unsafe {
                        assert!(core::slice::from_raw_parts(q, ql.size())
                            .iter()
                            .all(|&b| b == qtag));
                    }
                    heap.dealloc_cached(q, ql, &mut cache);
                }
                heap.drain_cache(&mut cache);
            });
        }
    });
    let mut cache = CpuCache::new();
    for q in &handoff {
        for (addr, ql, qtag) in q.lock().unwrap().drain(..) {
            let p = addr as *mut u8;
            unsafe {
                assert!(core::slice::from_raw_parts(p, ql.size())
                    .iter()
                    .all(|&b| b == qtag));
            }
            heap.dealloc_cached(p, ql, &mut cache);
        }
    }
    heap.drain_cache(&mut cache);
    empty(&heap);
}

#[test]
fn physical_numbers_reject_holes_slab_slots_freed_pages_and_non_payload_bytes() {
    const LOW: u64 = ram::LOW;
    const HIGH: u64 = 4 << 30;
    assert_eq!(ram::physical(LOW - PAGE as u64), LOW - PAGE as u64);
    assert_eq!(ram::physical(LOW), HIGH);
    for pa in [LOW, LOW + PAGE as u64, HIGH - PAGE as u64, HIGH - 1] {
        assert!(ram::offset(pa).is_none());
    }
    let grant = Grant::new(4 << 20);
    let heap = Arena::new();
    let usable = attach(&heap, &grant);
    let pool = heap.pools().next().unwrap();
    let base = pool.base - (LOW as usize - PAGE);
    assert!(heap.frame_at(grant.range().start).is_none());
    assert!(heap.frame_at(pool.base).is_none());
    let all = Layout::from_size_align(usable, PAGE).unwrap();
    // SAFETY: exercise the complete payload as one live, full-page allocation.
    unsafe {
        let p = heap.alloc(all);
        assert_eq!(p as usize, pool.base);
        assert_eq!(
            heap.frame_by_pa(base, LOW - PAGE as u64).unwrap().direct(),
            pool.base
        );
        assert_eq!(
            heap.frame_by_pa(base, HIGH).unwrap().direct(),
            pool.base + PAGE
        );
        for pa in [LOW, HIGH - PAGE as u64, HIGH + 1, u64::MAX] {
            assert!(heap.frame_by_pa(base, pa).is_none());
        }
        assert!(heap.frame_at(pool.base + usable).is_none());
        assert_eq!(
            heap.frame_at(pool.base + usable - PAGE).unwrap().page,
            pool.pages - 1
        );
        for shift in [12, 21, 30, 39] {
            let frame = heap.frame_at(pool.base).unwrap();
            assert_eq!(frame.table_shift(), None);
            frame.claim_table(shift);
            let alias = heap.frame_by_pa(base, LOW - PAGE as u64).unwrap();
            assert_eq!(alias.table_shift(), Some(shift));
            alias.release_table();
            assert_eq!(frame.table_shift(), None);
        }
        heap.dealloc(p, all);
        assert!(heap.frame_at(p as usize).is_none());
        let block = Layout::from_size_align(MIN, MIN).unwrap();
        let q = heap.alloc(block);
        assert!(!q.is_null());
        assert!(heap.frame_at(q as usize & !(PAGE - 1)).is_none());
        heap.dealloc(q, block);
    }
    empty(&heap);
}

#[test]
fn segmented_page_directory_covers_partial_and_adjacent_grants() {
    let grant = Grant::new(13 << 20);
    let heap = Arena::new();
    let start = grant.range().start;
    let end = grant.range().end;
    let mut ranges = Vec::new();
    let mut addr = start;
    for pages in [13, 2, 3, 193, 1099, 15, 1445] {
        let next = addr + pages * PAGE;
        ranges.push(addr..next);
        addr = next;
    }
    ranges.push(addr..end);
    for range in ranges.iter().rev() {
        assert!(unsafe { heap.add(range.clone()) });
    }
    for pool in heap.pools() {
        assert!(heap.index.get(pool.start).is_none());
        for page in 0..pool.pages {
            let addr = pool.base + page * PAGE;
            assert!(core::ptr::eq(heap.find(addr), pool));
            assert!(core::ptr::eq(heap.find(addr + PAGE - 1), pool));
        }
    }
    for addr in [0, start - 1, end, usize::MAX] {
        assert!(heap.index.get(addr).is_none());
    }
    empty(&heap);
}

#[test]
#[ignore = "manual constant-work PFN lookup diagnostic"]
fn physical_descriptor_lookup_by_grant_count() {
    use std::{hint::black_box, time::Instant};
    println!(
        "bytes Arena={} Pool={} Group={} Available={} Slots={}",
        size_of::<Arena>(),
        size_of::<Pool>(),
        size_of::<Group>(),
        size_of::<Available>(),
        size_of::<Slots>()
    );
    let grant = Grant::new(32 << 20);
    let heap = Arena::new();
    let mut addresses = Vec::new();
    for count in [1, 2, 32, 512] {
        while addresses.len() < count {
            let start = grant.range().start + addresses.len() * 16 * PAGE;
            assert!(unsafe { heap.add(start..start + 16 * PAGE) });
            let pool = heap.pools().next().unwrap();
            let page = pool.single(true).unwrap();
            addresses.push(pool.base + page * PAGE);
        }
        let nodes = usize::MAX - index::BUDGET.get();
        println!("directory grants={count} nodes={nodes}");
        let samples = 1 << 20;
        let mut times = [0u128; 5];
        for time in &mut times {
            let start = Instant::now();
            for i in 0..samples {
                let addr = addresses[i & (count - 1)];
                let pa = ram::physical((addr - grant.range().start) as u64);
                black_box(
                    heap.frame_by_pa(grant.range().start, black_box(pa))
                        .unwrap()
                        .direct(),
                );
            }
            *time = start.elapsed().as_nanos();
        }
        println!("grants={count} samples={samples} ns={times:?}");
    }
    for addr in addresses {
        let pool = heap.find(addr);
        pool.release((addr - pool.base) / PAGE, 1);
    }
    empty(&heap);
}

#[test]
fn grant_failure_keeps_prior_owners_and_publishes_no_partial_path() {
    let boot = Grant::new(128 << 10);
    let main = Grant::new(2 << 20);
    let extra = Grant::new(14 << 20);
    let heap = Arena::new();
    // Fixed boot boards cannot allocate the main grant's directory out
    // of their small boot heap. Both initial ranges are self-contained.
    index::BUDGET.set(0);
    attach(&heap, &boot);
    attach(&heap, &main);
    let before = heap.usage();
    let old = heap.first.load(Relaxed);
    index::BUDGET.set(3);
    assert!(!unsafe { heap.add(extra.range()) });
    assert_eq!(index::BUDGET.get(), 0);
    assert_eq!(heap.usage(), before);
    assert_eq!(heap.first.load(Relaxed), old);
    for pool in heap.pools() {
        assert!(core::ptr::eq(heap.find(pool.base), pool));
    }
    for addr in extra.range().step_by(PAGE) {
        assert!(heap.index.get(addr).is_none());
    }
    // One root plus at most two partial boundaries per remaining level.
    index::BUDGET.set(11);
    attach(&heap, &extra);
    let pool = heap.pools().next().unwrap();
    index::BUDGET.set(0);
    for addr in (pool.base..pool.end).step_by(PAGE) {
        assert!(core::ptr::eq(heap.find(addr), pool));
    }
    index::BUDGET.set(usize::MAX);
    empty(&heap);
}

#[test]
fn alias_pins_progress_while_first_installer_is_suspended() {
    use std::sync::{Arc, Barrier};
    let grant = Grant::new(1 << 20);
    let heap = Arena::new();
    attach(&heap, &grant);
    let layout = Layout::from_size_align(PAGE, PAGE).unwrap();
    let addr = unsafe { heap.alloc(layout) } as usize;
    let first = Arc::new(37u64);
    let barrier = Barrier::new(2);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let frame = heap.frame_at(addr).unwrap();
            // SAFETY: test holds the page and uses one erased type.
            unsafe {
                frame.pin::<Arc<dyn Send + Sync>>(|| {
                    barrier.wait();
                    barrier.wait();
                    first.clone()
                });
                assert!(frame.unpin::<Arc<dyn Send + Sync>>().is_none());
            }
        });
        barrier.wait();
        let alias = heap.frame_at(addr).unwrap();
        // SAFETY: none of the contending pins may observe the unwritten
        // payload, including a complete install/retire round trip.
        unsafe {
            alias.pin::<Arc<dyn Send + Sync>>(|| panic!("second owner"));
            alias.pin::<Arc<dyn Send + Sync>>(|| panic!("second owner"));
            assert!(alias.unpin::<Arc<dyn Send + Sync>>().is_none());
        }
        barrier.wait();
    });
    assert_eq!(Arc::strong_count(&first), 2);
    unsafe {
        let frame = heap.frame_at(addr).unwrap();
        let retired = frame.unpin::<Arc<dyn Send + Sync>>().unwrap();
        // The old Arc can outlive the last PTE while the next owner starts.
        let next = Arc::new(128u64);
        frame.pin::<Arc<dyn Send + Sync>>(|| next.clone());
        drop(retired);
        assert_eq!(Arc::strong_count(&first), 1);
        assert_eq!(Arc::strong_count(&next), 2);
        drop(frame.unpin::<Arc<dyn Send + Sync>>().unwrap());
        assert_eq!(Arc::strong_count(&next), 1);
        heap.dealloc(addr as *mut u8, layout);
    }
    empty(&heap);
}

#[test]
fn concurrent_alias_removal_and_new_first_pin_release_every_owner() {
    use std::sync::{Arc, Barrier};
    let grant = Grant::new(1 << 20);
    let heap = Arena::new();
    attach(&heap, &grant);
    let layout = Layout::from_size_align(PAGE, PAGE).unwrap();
    let addr = unsafe { heap.alloc(layout) } as usize;
    let owners: Vec<_> = (0..8u64).map(Arc::new).collect();
    let start = Barrier::new(owners.len());
    std::thread::scope(|scope| {
        for owner in &owners {
            scope.spawn(|| {
                start.wait();
                for _ in 0..20000 {
                    let alias = heap.frame_at(addr).unwrap();
                    // SAFETY: the test owns the page until every actor joined.
                    unsafe {
                        alias.pin::<Arc<dyn Send + Sync>>(|| owner.clone());
                        drop(alias.unpin::<Arc<dyn Send + Sync>>());
                    }
                }
            });
        }
    });
    assert!(owners.iter().all(|owner| Arc::strong_count(owner) == 1));
    let frame = heap.frame_at(addr).unwrap();
    unsafe {
        frame.claim_table(21);
        frame.payload::<[usize; 3]>().write([1, 2, 3]);
        frame.release_table();
        frame.pin(|| owners[0].clone());
        assert!(frame.unpin::<Arc<u64>>().is_some());
        heap.dealloc(addr as *mut u8, layout);
    }
    empty(&heap);
}

#[test]
fn former_slab_padding_cannot_look_like_a_pin() {
    use std::sync::Arc;
    let grant = Grant::new(2 * PAGE);
    let heap = Arena::new();
    assert_eq!(attach(&heap, &grant), PAGE);
    for class in 0..CLASSES {
        let layout = class_layout(class);
        let page = Layout::from_size_align(PAGE, PAGE).unwrap();
        unsafe {
            let obj = heap.alloc(layout);
            assert!(!obj.is_null());
            heap.dealloc(obj, layout);
            let p = heap.alloc(page);
            let frame = heap.frame_at(p as usize).unwrap();
            frame.pin(|| Arc::new(class));
            assert_eq!(*frame.unpin::<Arc<usize>>().unwrap(), class);
            heap.dealloc(p, page);
        }
    }
    empty(&heap);
}

#[test]
fn physical_discard_excludes_neighbours_and_is_reusable_after_rejection() {
    let grant = Grant::new(16 << 20);
    let heap = Arena::new();
    let total = attach(&heap, &grant);
    let pool = heap.pools().next().unwrap();
    let count = 4 * elastic::MIN_PAGES;
    pool.claim(0, count + 2).unwrap();
    let low = pool.base + PAGE;
    let high = pool.base + (count + 1) * PAGE;
    for accept in [false, true] {
        let mut sent = 0;
        pool.release(1, count);
        assert_eq!(
            heap.reclaim(
                || None,
                |start, bytes| {
                    sent += bytes;
                    assert!(start >= low);
                    assert!(start + bytes <= high);
                    assert_eq!((start | bytes) % elastic::BLOCK, 0);
                    assert!(pool.claim(1, count + 1).is_err());
                    assert!(heap.frame_at(start).is_none());
                    if accept {
                        unsafe { (start as *mut u8).write_bytes(0xa5, bytes) };
                    }
                    accept
                },
                |bytes| assert_eq!(bytes, 0)
            ),
            Some(0)
        );
        assert_eq!(
            sent,
            (high & !(elastic::BLOCK - 1)) - low.next_multiple_of(elastic::BLOCK)
        );
        assert_eq!(heap.usage(), (total, 2 * PAGE));
        heap.reclaim(|| None, |_, _| panic!("old hint replayed"), |_| {});
        pool.claim(1, count + 1).unwrap();
    }
    pool.release(0, count + 2);
    empty(&heap);
}

#[test]
fn elastic_idle_keeps_free_frames_and_limits_returns_to_the_requested_loan() {
    let grant = Grant::new(16 << 20);
    let heap = Arena::new();
    let total = attach(&heap, &grant);
    let pool = heap.pools().next().unwrap();
    let n = 4 * elastic::MIN_PAGES;
    let first = pool.run(n, elastic::BLOCK).unwrap();
    pool.release(first, n);
    heap.reclaim(
        || Some(0),
        |_, _| panic!("no pressure"),
        |b| assert_eq!(b, 0),
    );
    pool.claim(first, first + n).unwrap();
    pool.release(first, n);
    let mut offers = 0;
    heap.reclaim(
        || Some(elastic::BLOCK + 1),
        |_, _| {
            offers += 1;
            true
        },
        |b| assert_eq!(b, elastic::BLOCK),
    );
    assert_eq!(offers, 1);
    assert_eq!(heap.usage(), (total - elastic::BLOCK, 0));
    let extra = pool.single(false).unwrap();
    pool.release(extra, 1);
    heap.reclaim(
        || Some(elastic::BLOCK + 1),
        |_, _| panic!("loan already satisfied"),
        |b| assert_eq!(b, elastic::BLOCK),
    );
    heap.reclaim(
        || Some(2),
        |_, _| panic!("cancelling loan"),
        |b| assert_eq!(b, 0),
    );
    assert_eq!(heap.usage(), (total, 0));
    pool.claim(first, first + n).unwrap();
    pool.release(first, n);
    empty(&heap);
}

#[test]
fn fragmented_final_release_can_withdraw_and_regrow_the_original_grant() {
    let grant = Grant::new(10 << 20);
    let heap = Arena::new();
    let total = attach(&heap, &grant);
    let pool = heap.pools().next().unwrap();
    let start = pool.run(elastic::MIN_PAGES, elastic::BLOCK).unwrap();
    let address = pool.base + start * PAGE;
    let limit = start + elastic::MIN_PAGES;
    let last = limit - 11;
    let frame = heap.frame_at(pool.base + last * PAGE).unwrap();
    let device = std::sync::Arc::new(42);
    unsafe { frame.pin(|| device.clone()) };
    // A mixed sequence of whole pages and cache batches leaves the
    // translation and device reference in place until their last owner.
    pool.release(start, last - start);
    for page in last + 1..limit {
        pool.release_group_mask(page / WORD, 1 << (page % WORD), 1);
    }
    heap.reclaim(|| None, |_, _| panic!("live device page returned"), |_| {});
    assert_eq!(
        *unsafe { frame.unpin::<std::sync::Arc<i32>>() }.unwrap(),
        42
    );
    pool.release_group_mask(last / WORD, 1 << (last % WORD), 1);
    let lent = heap.reclaim(
        || Some(elastic::BLOCK),
        |at, bytes| {
            assert_eq!((at, bytes), (address, elastic::BLOCK));
            assert_eq!(
                heap.reclaim(|| Some(0), |_, _| unreachable!(), |_| unreachable!()),
                None
            );
            assert!(pool.claim(start, limit).is_err());
            true
        },
        |bytes| assert_eq!(bytes, elastic::BLOCK),
    );
    assert_eq!(lent, Some(elastic::BLOCK));
    assert_eq!(heap.usage(), (total - elastic::BLOCK, 0));
    assert!(pool.claim(start, limit).is_err());
    for page in start..limit {
        assert!(heap.frame_at(pool.base + page * PAGE).is_none());
    }
    heap.reclaim(
        || Some(0),
        |_, _| panic!("reactivation needs no device"),
        |_| {},
    );
    assert_eq!(heap.usage(), (total, 0));
    pool.claim(start, limit).unwrap();
    assert!(heap.frame_at(address).is_some());
    pool.release(start, elastic::MIN_PAGES);
    empty(&heap);
}

#[test]
fn a_new_request_can_retry_a_rejected_grant_without_polling_the_host() {
    let grant = Grant::new(12 << 20);
    let heap = Arena::new();
    let total = attach(&heap, &grant);
    let block = elastic::BLOCK;
    let mut attempts = 0;
    heap.reclaim(
        || Some(2 * block + 1),
        |_, _| {
            attempts += 1;
            attempts == 1
        },
        |bytes| assert_eq!(bytes, block),
    );
    assert!(attempts > 1);
    heap.reclaim(
        || Some(2 * block + 1),
        |_, _| panic!("idle must not retry a failed offer"),
        |bytes| assert_eq!(bytes, block),
    );
    heap.reclaim(
        || Some(2 * block + 2),
        |_, _| true,
        |bytes| assert_eq!(bytes, 2 * block),
    );
    assert_eq!(heap.usage(), (total - 2 * block, 0));
    heap.reclaim(
        || Some(block + 3),
        |_, _| unreachable!(),
        |bytes| assert_eq!(bytes, block),
    );
    heap.reclaim(
        || Some(4),
        |_, _| unreachable!(),
        |bytes| assert_eq!(bytes, 0),
    );
    assert_eq!(heap.usage(), (total, 0));
    empty(&heap);
}

#[test]
fn short_grants_and_busy_collectors_never_block_unrelated_pages() {
    use std::sync::mpsc::channel;
    let grant = Grant::new(8 << 20);
    let heap = Arena::new();
    let total = attach(&heap, &grant);
    let pool = heap.pools().next().unwrap();
    std::thread::scope(|scope| {
        let (tx, rx) = channel();
        let (go, done) = channel();
        let shared = &heap;
        let collector = scope.spawn(move || {
            let mut first = true;
            shared.reclaim(
                || Some(2 * elastic::BLOCK),
                |at, _| {
                    if !core::mem::take(&mut first) {
                        return false;
                    }
                    tx.send(at).unwrap();
                    done.recv_timeout(std::time::Duration::from_secs(3))
                        .unwrap();
                    true
                },
                |_| {},
            )
        });
        let address = rx.recv().unwrap();
        let page = pool.single(false).unwrap();
        let other = pool.base + page * PAGE;
        assert!(!(address..address + elastic::BLOCK).contains(&other));
        assert!(heap.frame_at(other).is_some());
        assert_eq!(
            heap.reclaim(|| Some(0), |_, _| unreachable!(), |_| unreachable!()),
            None
        );
        go.send(()).unwrap();
        assert_eq!(collector.join().unwrap(), Some(elastic::BLOCK));
        assert_eq!(heap.usage(), (total - elastic::BLOCK, PAGE));
        pool.release(page, 1);
    });
    heap.reclaim(|| Some(0), |_, _| true, |_| {});
    empty(&heap);
}

#[test]
fn cross_cpu_release_before_allocation_flush_never_wraps_peak() {
    let heap = Arena::new();
    let mut a = CpuCache::new();
    let mut b = CpuCache::new();
    a.used_delta = 8192;
    b.used_delta = -8192;
    heap.flush_accounting(&mut b);
    heap.adjust(4096);
    assert_eq!(heap.peak.load(Relaxed), 0);
    heap.flush_accounting(&mut a);
    assert_eq!(heap.peak.load(Relaxed), 4096);
    heap.adjust(-4096);
    empty(&heap);
}

#[test]
fn new_grant_funds_its_own_lookup_after_all_earlier_pages_are_taken() {
    let grants = [
        Grant::new(2 << 20),
        Grant::new(2 << 20),
        Grant::new(2 << 20),
    ];
    let arena = Arena::new();
    for grant in &grants[..2] {
        attach(&arena, grant);
        let pool = arena.pools().next().unwrap();
        pool.claim(0, pool.pages).unwrap();
    }
    let (total, reserved) = arena.usage();
    assert_eq!(total, reserved);
    attach(&arena, &grants[2]);
    let pool = arena.pools().next().unwrap();
    assert!(pool.reserved.load(Relaxed) > 0);
    let page = pool.single(true).unwrap();
    let addr = pool.base + page * PAGE;
    assert_eq!(arena.frame_at(addr).unwrap().direct(), addr);
    pool.release(page, 1);
    for prior in arena.pools().skip(1) {
        prior.release(0, prior.pages);
    }
    empty(&arena);
}

#[test]
fn independently_returned_file_frames_reuse_the_same_extent() {
    let grant = Grant::new(8 << 20);
    let heap = Arena::new();
    attach(&heap, &grant);
    let pool = heap.pools().next().unwrap();
    let first = pool.file_frames(64, true).unwrap();
    for turn in 0..32 {
        let run = (pool.base + first * PAGE) as *mut u8;
        assert!(unsafe { core::slice::from_raw_parts(run, 64 * PAGE) }
            .iter()
            .all(|&x| x == 0));
        unsafe { run.write_bytes(0xe1, 64 * PAGE) };
        for i in 0..64 {
            pool.release_run_frame(first + ((turn + 19 * i) % 64));
        }
        assert_eq!(pool.file_frames(64, true), Some(first));
    }
    pool.release(first, 64);
    empty(&heap);
}

#[test]
fn page_batches_reuse_the_released_working_set_in_both_free_orders() {
    let heap = Arena::new();
    let grant = Grant::new(8 << 20);
    attach(&heap, &grant);
    let layout = Layout::from_size_align(PAGE, PAGE).unwrap();
    let mut cache = CpuCache::new();
    let mut original = Vec::new();
    for round in 0..3 {
        let mut pages = Vec::new();
        for _ in 0..(4 * WORD) {
            let ptr = heap.alloc_cached(layout, &mut cache, 0);
            assert!(!ptr.is_null());
            pages.push(ptr);
        }
        pages.sort_unstable();
        if round == 0 {
            original = pages.clone()
        } else {
            assert_eq!(pages, original);
        }
        if round == 1 {
            pages.reverse();
        }
        for ptr in pages {
            heap.dealloc_cached(ptr, layout, &mut cache);
        }
        heap.drain_cache(&mut cache);
        empty(&heap);
    }
}

#[test]
fn both_cursors_reuse_released_pages_before_crossing_into_fresh_groups() {
    let grant = Grant::new(4 << 20);
    let heap = Arena::new();
    attach(&heap, &grant);
    let pool = heap.pools().next().unwrap();
    for high in [true, false] {
        let first = pool.single(high).unwrap();
        let mut held = Vec::new();
        loop {
            let page = pool.single(high).unwrap();
            held.push(page);
            if page / WORD != first / WORD {
                break;
            }
        }
        pool.release(first, 1);
        assert_eq!(pool.single(high), Some(first));
        for page in held.into_iter().chain([first]) {
            pool.release(page, 1);
        }
    }
    empty(&heap);
}

#[test]
fn another_cpu_can_refill_from_drained_frames() {
    let grant = Grant::new(4 << 20);
    let heap = Arena::new();
    attach(&heap, &grant);
    let pool = heap.pools().next().unwrap();
    let mut held = Vec::new();
    let mut owner = CpuCache::new();
    for _ in 0..WORD * 2 {
        held.push(pool.single_batch(1, &mut owner.frames).unwrap());
    }
    let first = held[0];
    owner.frames.push(first);
    heap.drain_frames(&mut owner.frames, 1);
    let mut other = CpuCache::new();
    assert_eq!(pool.single_batch(1, &mut other.frames), Some(first));
    for addr in held {
        pool.release((addr - pool.base) / PAGE, 1);
    }
    empty(&heap);
}

#[test]
fn advice_stops_at_grant_edges_and_skips_cold_alignment_gaps() {
    let b = elastic::BLOCK;
    let advice = growth::Advice::new(5, 113);
    assert_eq!(advice.claim(4 * b, b), None);
    assert_eq!(advice.claim(113 * b, PAGE), None);
    assert_eq!(advice.claim(5 * b - PAGE, 2 * PAGE), Some(5 * b..13 * b));
    assert_eq!(advice.claim(113 * b - PAGE, PAGE), Some(105 * b..113 * b));
    assert_eq!(advice.claim(32 * b, PAGE), Some(32 * b..40 * b));
    advice.stop();
    assert_eq!(advice.claim(40 * b, PAGE), None);
}

#[test]
fn advice_concurrent_fronts_never_claim_the_same_block() {
    let b = elastic::BLOCK;
    let advice = growth::Advice::new(4, 17);
    let seen = AtomicU64::new(0);
    std::thread::scope(|scope| {
        for i in 0..16 {
            let advice = &advice;
            let seen = &seen;
            scope.spawn(move || {
                for p in 0..13 {
                    if let Some(r) = advice.claim((4 + (p + i) % 13) * b, PAGE) {
                        assert!(r.len() <= 8 * b);
                        for n in r.start / b..r.end / b {
                            let bit = 1 << n;
                            assert_eq!(seen.fetch_or(bit, Relaxed) & bit, 0);
                        }
                    }
                }
            });
        }
    });
    assert!(seen.load(Relaxed) > 0);
}

#[test]
fn large_file_run_is_aligned_and_reusable_after_nonsequential_withdrawal() {
    let grant = Grant::new(12 << 20);
    let heap = Arena::new();
    assert!(unsafe { heap.donate(grant.range(), false) });
    let pool = heap.pools().next().unwrap();
    let n = elastic::MIN_PAGES;
    let first = pool.file_frames(n, false).unwrap();
    let ptr = (pool.base + first * PAGE) as *mut u8;
    assert!((ptr as usize).is_multiple_of(elastic::BLOCK));
    // SAFETY: the whole contiguous claim is exclusively held by the test.
    unsafe {
        ptr.write_bytes(0xa5, n * PAGE);
    }
    for i in (0..n).step_by(2).chain((1..n).step_by(2).rev()) {
        pool.release_run_frame(first + i);
    }
    assert_eq!(pool.file_frames(n, true), Some(first));
    assert!(unsafe { core::slice::from_raw_parts(ptr, n * PAGE) }
        .iter()
        .all(|b| *b == 0));
    pool.release(first, n);
    empty(&heap);
}

#[test]
fn file_frame_claims_clear_reused_slab_or_frame_bytes_in_a_pristine_pool() {
    let grant = Grant::new(6 << 20);
    unsafe { grant.0.write_bytes(0, grant.1.size()) };
    let heap = Arena::new();
    assert!(unsafe { heap.donate(grant.range(), true) });
    let pool = heap.pools().next().unwrap();
    let mut cache = CpuCache::new();
    let layout = Layout::from_size_align(PAGE, PAGE).unwrap();
    let p = heap.alloc_cached(layout, &mut cache, 0);
    assert!(!p.is_null());
    unsafe { p.write_bytes(77, PAGE) };
    heap.dealloc_cached(p, layout, &mut cache);
    heap.drain_cache(&mut cache);
    let mut all = Vec::new();
    for n in [64, 16, 3, 63, 2, 1] {
        while let Some(i) = pool.file_frames(n, true) {
            let ptr = (pool.base + i * PAGE) as *mut u8;
            assert!(unsafe { core::slice::from_raw_parts(ptr, n * PAGE) }
                .iter()
                .all(|b| *b == 0));
            unsafe { ptr.write_bytes(1, n * PAGE) };
            all.push((i, n));
        }
    }
    assert_eq!(all.iter().map(|(_, n)| *n).sum::<usize>(), pool.pages);
    for (i, n) in all {
        pool.release(i, n);
    }
    empty(&heap);
}
