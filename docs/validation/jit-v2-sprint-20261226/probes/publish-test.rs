// SPDX-License-Identifier: GPL-3.0-or-later
#[test]
fn bench_publication_only() {
    let n = 12_000u64;
    for (pages, old) in [(1u64, false), (1536, true)] {
        let mut ready = (0..n)
            .map(|i| {
                let mut b = Vec::new();
                let index = |x: u64| {
                    1024 + (x % pages) * 1024
                        + (x / pages / 8) * (pages * 1024)
                        + (x / pages % 8) * 128
                };
                for j in 0..8 {
                    let a = if j >= 6 && old && i != 0 { i - 1 } else { i };
                    let id = index(a) + 16 * if a != i { j - 6 } else { j };
                    let mut block = sample(id, false);
                    block.source = (id..id + 12).map(|x| x as u32).collect();
                    block.translation.translated = 12;
                    b.push(block)
                }
                b
            })
            .collect::<Vec<_>>();
        let cache = Cache::default();
        let t = std::time::Instant::now();
        for b in ready.drain(..) {
            let block = cache.publish_batch(b).unwrap();
            std::hint::black_box(block);
        }
        let elapsed = t.elapsed().as_nanos();
        let count = cache.pool.lock().unwrap().blocks.len();
        assert_eq!(
            count,
            if old {
                (n * 6 + 2) as usize
            } else {
                (n * 8) as usize
            }
        );
        eprintln!("PUBLISH {pages} {count} {elapsed}");
    }
}
