// SPDX-License-Identifier: GPL-3.0-or-later
//! Only linked into explicit two-processor test images. Each CPU creates
//! one batch while its peer does the same, then consumes the other batch.
use super::*;

// Exercise every class on the production heap, including per-CPU caches.
const SLABS_PER_ROUND: usize = 8;
const OBJECTS: usize = SLABS_PER_ROUND + 2;
const ROUNDS: usize = 256;
static ROWS: [[AtomicPtr<u8>; OBJECTS]; 2] =
    [const { [const { AtomicPtr::new(null_mut()) }; OBJECTS] }; 2];
static STAGE: [AtomicUsize; 2] = [const { AtomicUsize::new(0) }; 2];

// Test barrier only. A failed peer terminates the test, never the kernel
// allocator's progress. The monitor also bounds the entire experiment.
fn barrier(cpu: usize, stage: usize) {
    STAGE[cpu].store(stage, Release);
    for _ in 0..100_000_000 {
        if STAGE[cpu ^ 1].load(Acquire) >= stage {
            return;
        }
        core::hint::spin_loop();
    }
    panic!("allocation probe peer timeout");
}
fn layout(round: usize, i: usize) -> Layout {
    if i < SLABS_PER_ROUND {
        class_layout((round + i) % CLASSES)
    } else {
        Layout::from_size_align(PAGE << (i - SLABS_PER_ROUND), PAGE).unwrap()
    }
}

pub(crate) fn run(cpu: usize) {
    if cpu == 0 {
        HEAP.prepare();
    }
    barrier(cpu, 1);
    let initial = HEAP.usage().1;
    barrier(cpu, 2);
    for round in 0..ROUNDS {
        for i in 0..OBJECTS {
            let layout = layout(round, i);
            // SAFETY: the current CPU owns this row before publication.
            unsafe {
                let ptr = objects::ALLOCATOR.alloc(layout);
                assert!(!ptr.is_null() && ptr as usize % layout.align() == 0);
                ptr.write_bytes((round + i + cpu * 71) as u8, layout.size());
                ROWS[cpu][i].store(ptr, Relaxed);
            }
        }
        barrier(cpu, round * 2 + 3);
        for i in 0..OBJECTS {
            let layout = layout(round, i);
            let ptr = ROWS[cpu ^ 1][i].swap(null_mut(), Relaxed);
            assert!(!ptr.is_null());
            // SAFETY: after the barrier only this CPU owns the peer row.
            unsafe {
                let new_len = if i == 0 { PAGE } else { layout.size() / 2 };
                let new = objects::ALLOCATOR.realloc(ptr, layout, new_len);
                assert!(!new.is_null() && new as usize % layout.align() == 0);
                let bytes = core::slice::from_raw_parts(new, new_len.min(layout.size()));
                assert!(bytes
                    .iter()
                    .all(|&b| b == (round + i + (cpu ^ 1) * 71) as u8));
                objects::ALLOCATOR.dealloc(
                    new,
                    Layout::from_size_align(new_len, layout.align()).unwrap(),
                );
            }
        }
        barrier(cpu, round * 2 + 4);
    }
    drain_local();
    barrier(cpu, ROUNDS * 2 + 3);
    if cpu == 0 {
        objects::collect();
        drain_frames();
    }
    barrier(cpu, ROUNDS * 2 + 4);
    assert_eq!(HEAP.usage().1, initial);
    assert_eq!(HEAP.used.load(Relaxed), 0);
    assert!(HEAP.peak.load(Relaxed) <= HEAP.usage().0);
    assert_eq!(HEAP.requests.load(Relaxed), HEAP.releases.load(Relaxed));
    barrier(cpu, ROUNDS * 2 + 5);
}
