// SPDX-License-Identifier: GPL-3.0-or-later
//! Compare mark + joined drain with the former flat scan. Excludes PTE walks,
//! the file provider, writeback and VM exits. Run optimized on an idle host.
use std::{
    hint::black_box,
    sync::atomic::{AtomicU64, Ordering::Relaxed},
    time::Instant,
};
use trames_execution::memory::dirty::DirtyPages;

fn sample(n: usize, mut run: impl FnMut() -> usize) -> f64 {
    let start = Instant::now();
    for _ in 0..n {
        black_box(run());
    }
    start.elapsed().as_secs_f64() * 1e9 / n as f64
}
fn compare(pages: usize, dirty: usize) {
    let journal = DirtyPages::new(pages);
    let zeros = || {
        (0..pages.div_ceil(64))
            .map(|_| AtomicU64::new(0))
            .collect::<Vec<_>>()
    };
    let flat = zeros();
    let hardware = zeros();
    let inputs: Vec<_> = (0..dirty)
        .map(|i| (pages - 1) - i * pages / dirty)
        .collect();
    let mut before = || {
        for &frame in &inputs {
            let bit = 1 << (frame % 64);
            let (w, h) = (&flat[frame / 64], &hardware[frame / 64]);
            h.fetch_or(bit, Relaxed);
            w.fetch_or(bit, Relaxed);
        }
        let mut count = 0;
        for (i, (w, h)) in flat.iter().zip(&hardware).enumerate() {
            let mut pending = w.load(Relaxed);
            while pending != 0 {
                let idx = pending.trailing_zeros() as usize;
                let bit = 1 << idx;
                let armed = h.load(Relaxed) & bit != 0;
                black_box((i * 64 + idx, armed));
                count += 1;
                if armed {
                    h.fetch_and(!bit, Relaxed);
                }
                pending &= pending - 1;
                w.store(pending, Relaxed);
            }
        }
        count
    };
    let mut after = || {
        for &frame in &inputs {
            journal.arm_joined(frame);
        }
        let mut count = 0;
        journal
            .commit(false, |i, armed| {
                black_box((i, armed));
                count += 1;
                Ok::<_, ()>(())
            })
            .unwrap();
        count
    };
    assert_eq!(before(), dirty);
    assert_eq!(after(), dirty);
    let n = 5_000_000 / (1 + flat.len() + dirty * 8);
    let mut a = [0.; 9];
    let mut b = [0.; 9];
    for i in 0..9 {
        if i % 2 == 0 {
            a[i] = sample(n, &mut before);
            b[i] = sample(n, &mut after);
        } else {
            b[i] = sample(n, &mut after);
            a[i] = sample(n, &mut before);
        }
    }
    a.sort_by(f64::total_cmp);
    b.sort_by(f64::total_cmp);
    println!("{pages:8} {dirty:8} {:12.1} {:12.1}", a[4], b[4]);
}
fn main() {
    println!("  frames    dirty      flat_ns   journal_ns");
    for pages in [4096, 65536, 262144] {
        let mut counts = vec![0, 1, 64, pages / 64, pages];
        counts.dedup();
        for dirty in counts {
            compare(pages, dirty);
        }
    }
}
