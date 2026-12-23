// SPDX-License-Identifier: GPL-3.0-or-later
//! Diagnostic builds only. Fragment the real physical grant before the
//! Session starts, hand live allocations between CPUs, restore the grant,
//! then run an unmodified userspace program using the same allocator.
use super::*;
use crate::session::CPUS;
static STEP: [AtomicUsize; CPUS] = [const { AtomicUsize::new(0) }; CPUS];
static ROW: [AtomicPtr<u8>; CPUS] = [const { AtomicPtr::new(null_mut()) }; CPUS];

static LIVE_STACKS: AtomicUsize = AtomicUsize::new(0);
static STACK_BYTES: AtomicUsize = AtomicUsize::new(0);
static STACK_USED: AtomicUsize = AtomicUsize::new(0);
static STACKS_RELEASED: AtomicUsize = AtomicUsize::new(0);
static MOST_BACKING: AtomicUsize = AtomicUsize::new(0);
static START_BACKING: AtomicUsize = AtomicUsize::new(0);
const DORMANT: usize = 512;

pub(super) fn prepare_stack(base: usize, bytes: usize) {
    prepare_page(base + bytes - PAGE);
    STACK_BYTES.store(bytes, Relaxed);
    LIVE_STACKS.fetch_add(1, Relaxed);
}

pub(super) fn prepare_page(base: usize) {
    // SAFETY: the fresh, resident page is private until publication.
    unsafe { (base as *mut u8).write_bytes(0xa5, PAGE) }
}

pub(super) fn measure_stack(base: usize, bytes: usize) {
    let resident = (base..base + bytes)
        .step_by(PAGE)
        .filter(|&va| scatter::backing(va).is_some())
        .count();
    MOST_BACKING.fetch_max(resident * PAGE, Relaxed);
    // A write watermark, not an SP bound. A dead stack can contain padding
    // with no Rust value. Inspect only the underlying machine words, after
    // the final switch out and before releasing the still-mapped pages.
    'pages: for page in (0..bytes).step_by(PAGE) {
        if scatter::backing(base + page).is_none() {
            continue;
        }
        for offset in (page..page + PAGE).step_by(8) {
            let word: u64;
            // SAFETY: aligned supervisor RAM, with no remaining concurrent user.
            unsafe {
                #[cfg(target_arch = "aarch64")]
                core::arch::asm!("ldr {}, [{}]", out(reg) word, in(reg) base + offset,
                options(readonly, nostack, preserves_flags));
                #[cfg(target_arch = "x86_64")]
                core::arch::asm!("mov {}, [{}]", out(reg) word, in(reg) base + offset,
                options(readonly, nostack, preserves_flags));
            }
            if word != 0xa5a5_a5a5_a5a5_a5a5 {
                STACK_USED.fetch_max(bytes - offset, Relaxed);
                break 'pages;
            }
        }
    }
    STACKS_RELEASED.fetch_add(1, Relaxed);
    assert_ne!(LIVE_STACKS.fetch_sub(1, Relaxed), 0);
}

pub(crate) fn stack_pressure() -> [u64; 3] {
    [
        DORMANT as u64,
        START_BACKING.load(Relaxed) as u64,
        MOST_BACKING.load(Relaxed) as u64,
    ]
}

pub(crate) fn stack_usage() -> [u64; 4] {
    assert_eq!(LIVE_STACKS.load(Relaxed), 0);
    [
        0x5452414d53544b31,
        STACK_BYTES.load(Relaxed) as u64,
        STACK_USED.load(Relaxed) as u64,
        STACKS_RELEASED.load(Relaxed) as u64,
    ]
}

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
    migrate_kernel_stack(cpu);
}

/// Use the production task switch, with a different caller and record on
/// every CPU. No user root, simulator or host task supplies the saved stack.
fn migrate_kernel_stack(cpu: usize) {
    use trames_shared::kernel_stack::TaskStack;
    static OWNER: trames_shared::Published<TaskStack> = trames_shared::Published::new();
    let owner = OWNER.get_or_publish(TaskStack::default);
    static STACK: AtomicUsize = AtomicUsize::new(0);
    if cpu == 0 {
        assert!(reserve_stacks());
        // A failed stack allocation must not leave held guard leaves.
        with_pressure(0, &mut || assert!(owner.prepare().is_none()));
        // Greater than the whole image if all reserved pages were resident.
        let tasks: alloc::vec::Vec<_> = (0..DORMANT).map(|_| TaskStack::default()).collect();
        let before = mapping_stats()[0];
        for task in &tasks {
            task.prepare().expect("dormant stack");
        }
        let backing = (mapping_stats()[0] - before) * PAGE;
        assert_eq!(backing, DORMANT * PAGE);
        START_BACKING.store(backing, Relaxed);
        drop(tasks);
        owner.prepare().expect("kernel stack");
        // Grow the actual stack even when the ordinary frame pool is empty.
        with_pressure(0, &mut || {
            owner.run(|| {
                let row = core::hint::black_box([0x55u8; PAGE * 5]);
                assert_eq!(core::hint::black_box(&row)[0], 0x55);
            });
            assert!(TaskStack::default().prepare().is_none());
        });
        assert!(reserve_stacks());
    }
    rendezvous(cpu, 36);
    for turn in 0..CPUS * 2 {
        if turn % CPUS == cpu {
            let mut local = 0usize;
            owner.dispatch(&mut local, |value| {
                assert_eq!(*value, turn);
                let marker = core::hint::black_box([turn; 128]);
                let address = core::hint::black_box(marker.as_ptr()) as usize;
                assert!(scatter::backing(address).is_some());
                let previous = STACK.swap(address, Relaxed);
                assert!(turn == 0 || previous == address);
                (
                    (),
                    Some(move |next: Option<&mut usize>| {
                        let n = marker[turn % marker.len()] + 1;
                        assert_eq!(crate::session::trames_guest_cpu(), n % CPUS);
                        *next.unwrap() = n;
                    }),
                )
            });
            owner.run(|| {
                let nested = core::hint::black_box(1u64);
                assert!(
                    scatter::backing(core::hint::black_box(&nested) as *const _ as usize).is_some()
                );
            });
        }
        rendezvous(cpu, 37 + turn);
    }
    if cpu == 0 {
        let mut value = 0usize;
        owner.withdraw(&mut value);
        assert_eq!(value, CPUS * 2);
        owner.retire();
        assert!(scatter::backing(STACK.load(Relaxed)).is_none());
        #[cfg(target_arch = "x86_64")]
        {
            let bytes = trames_shared::kernel_stack::RESERVE;
            let base = scatter::trames_kernel_stack_allocate(bytes);
            assert_ne!(base, 0);
            crate::time::probe_idle_stack_boundary(base, bytes, |va| scatter::backing(va).is_some());
            scatter::trames_kernel_stack_release(base, bytes);
        }
        let [mapped, unmapped, _] = mapping_stats();
        assert_eq!(mapped, unmapped);
    }
    rendezvous(cpu, 37 + CPUS * 2);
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
