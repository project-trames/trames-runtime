// SPDX-License-Identifier: GPL-3.0-or-later
//! Diagnostic builds only. Fragment the real physical grant before the
//! Session starts, hand live allocations between CPUs, restore the grant,
//! then run an unmodified userspace program using the same allocator.
use super::*;
use crate::session::CPUS;
static STEP: [AtomicUsize; CPUS] = [const { AtomicUsize::new(0) }; CPUS];
static ROW: [AtomicPtr<u8>; CPUS] = [const { AtomicPtr::new(null_mut()) }; CPUS];

fn rendezvous(cpu: usize, stage: usize) {
    STEP[cpu].store(stage, Release);
    for peer in &STEP {
        for _ in 0..100_000_000 {
            if peer.load(Acquire) >= stage {
                break;
            }
            core::hint::spin_loop();
        }
        assert!(peer.load(Acquire) >= stage, "scatter test peer timeout");
    }
}

pub(crate) fn run(cpu: usize) {
    rendezvous(cpu, 1);
    let pool = HEAP.pools().next().unwrap();
    let prefix = pool.reserved.load(Relaxed) / PAGE;
    rendezvous(cpu, 2);
    if cpu == 0 {
        for i in (prefix..pool.pages).step_by(2) {
            pool.claim(i, i + 1).unwrap();
        }
        // All free pages would fit the payload, but building initially
        // absent page tables consumes some. Roll back every payload page.
        let before = pool.reserved.load(Relaxed);
        let bytes = pool.pages * PAGE - before;
        assert!(HEAP.scatter(bytes, PAGE).is_none());
        assert_eq!(
            pool.reserved.load(Relaxed),
            before + mapping_stats()[2] * PAGE
        );
    }
    rendezvous(cpu, 3);
    let layout = Layout::from_size_align(PAGE * 513, PAGE * 16).unwrap();
    for round in 0..8 {
        let stage = 4 + round * 3;
        // On x86 this is a local CR3 checkpoint, never a remote spin.
        crate::arch::kernel_map::reusable();
        rendezvous(cpu, stage);
        let ptr = unsafe { HEAP.alloc(layout) };
        assert!(scatter::contains(ptr as usize));
        assert!((ptr as usize).is_multiple_of(layout.align()));
        for i in 0..513 {
            let p = unsafe { ptr.add(i * PAGE) };
            let tag = (round * CPUS + cpu) ^ (i << 16);
            unsafe {
                p.cast::<usize>().write_volatile(tag);
                assert_eq!(
                    (direct_page(p as usize) as *const usize).read_volatile(),
                    tag
                );
            }
        }
        ROW[cpu].store(ptr, Relaxed);
        rendezvous(cpu, stage + 1);
        let peer = (cpu + 1) % CPUS;
        let old = ROW[peer].load(Relaxed);
        // SAFETY: exclusively handed off by the preceding test barrier.
        unsafe {
            for i in 0..513 {
                assert_eq!(
                    old.add(i * PAGE).cast::<usize>().read_volatile(),
                    (round * CPUS + peer) ^ (i << 16)
                );
            }
            let small = HEAP.realloc(old, layout, PAGE * 3);
            assert_eq!(small, old);
            assert!(scatter::backing(old as usize + PAGE * 3).is_none());
            let grown = HEAP.realloc(
                small,
                Layout::from_size_align(PAGE * 3, layout.align()).unwrap(),
                layout.size(),
            );
            assert!(!grown.is_null());
            for i in 0..3 {
                assert_eq!(
                    grown.add(i * PAGE).cast::<usize>().read_volatile(),
                    (round * CPUS + peer) ^ (i << 16)
                );
            }
            HEAP.dealloc(grown, layout);
        }
        rendezvous(cpu, stage + 2);
    }
    crate::arch::kernel_map::reusable();
    rendezvous(cpu, 28);
    if cpu == 0 {
        let old = unsafe { HEAP.alloc(layout) };
        assert!(scatter::contains(old as usize));
        unsafe { old.write_bytes(0xa7, layout.size()) };
        ROW[0].store(old, Relaxed);
    }
    rendezvous(cpu, 29);
    let old = ROW[0].load(Relaxed);
    assert_eq!(unsafe { old.read_volatile() }, 0xa7);
    rendezvous(cpu, 30);
    if cpu == 0 {
        unsafe { HEAP.dealloc(old, layout) };
    }
    rendezvous(cpu, 31);
    crate::arch::kernel_map::reusable();
    rendezvous(cpu, 32);
    if cpu == 0 {
        let page = unsafe { HEAP.alloc_zeroed(layout) };
        assert_eq!(page, old);
        ROW[0].store(page, Relaxed);
    }
    rendezvous(cpu, 33);
    let page = ROW[0].load(Relaxed);
    assert_eq!(unsafe { page.read_volatile() }, 0);
    rendezvous(cpu, 34);
    if cpu == 0 {
        assert!(unsafe { core::slice::from_raw_parts(page, layout.size()) }
            .iter()
            .all(|&v| v == 0));
        unsafe { HEAP.dealloc(page, layout) };
        for i in (prefix..pool.pages).step_by(2) {
            pool.release(i, 1);
        }
        let [mapped, unmapped, tables] = mapping_stats();
        assert_eq!(mapped, unmapped);
        assert_eq!(pool.reserved.load(Relaxed), (prefix + tables) * PAGE);
        assert_eq!(HEAP.used.load(Relaxed), 0);
        crate::cpu::probe_user_tables(with_pressure);
        drain_local();
        assert_eq!(HEAP.used.load(Relaxed), 0);
        assert_eq!(pool.reserved.load(Relaxed), (prefix + tables) * PAGE);
    }
    rendezvous(cpu, 35);
}

// All other CPUs remain at the test barrier. Leave exactly n real
// whole pages in the allocator, using the real page table allocation path.
fn with_pressure(remaining: usize, probe: &mut dyn FnMut()) {
    let pool = HEAP.pools().next().unwrap();
    let mut held = alloc::vec::Vec::with_capacity(pool.pages);
    drain_local();
    let initial = pool.reserved.load(Relaxed);
    let free = pool.pages - initial / PAGE;
    for _ in remaining..free {
        held.push(pool.single(true).unwrap());
    }
    let before = pool.reserved.load(Relaxed);
    assert_eq!(before + remaining * PAGE, pool.pages * PAGE);
    probe();
    drain_local();
    assert_eq!(pool.reserved.load(Relaxed), before);
    for page in held {
        pool.release(page, 1);
    }
    // The holder list itself has just gone back to the allocator.
}

/// Remove a real, accessed supervisor alias while a user root is retained.
/// This uses the normal allocator and normal invalidation, no fake epoch.
#[cfg(session_write_probe)]
pub(crate) fn withdraw_alias() {
    let start = HEAP.scatter(PAGE, PAGE).expect("diagnostic alias");
    let ptr = start as *mut usize;
    let direct = direct_page(start) as *const usize;
    // SAFETY: this probe is the only owner. The last access is before unmap.
    unsafe {
        ptr.write_volatile(start);
        assert_eq!(direct.read_volatile(), start);
    }
    HEAP.unmap(start, PAGE);
    assert!(scatter::backing(start).is_none());
}
