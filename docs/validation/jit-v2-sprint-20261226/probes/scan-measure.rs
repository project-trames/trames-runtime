// SPDX-License-Identifier: GPL-3.0-or-later
use std::{hint::black_box, time::Instant};
use trames_memory::{parallel::Registry, CpuMemory, Memory, Permissions};
fn main() {
    let mut memory = Memory::default();
    memory.map(0x1000, 4096, Permissions::RW).unwrap();
    let words: [u32; 1024] = std::array::from_fn(|i| 0xa512_0000 + i as u32);
    for (i, w) in words.iter().enumerate() {
        memory
            .write_array(0x1000 + i as u64 * 4, w.to_le_bytes())
            .unwrap();
    }
    memory.protect(0x1000, 4096, Permissions::RX).unwrap();
    let mut registry = Registry::default();
    let mut view = memory.parallel_view(&mut registry).unwrap();
    view.enable_fastmem();
    for n in [1, 8, 32, 64, 65, 128, 256, 1024] {
        let iters = if n > 128 { 60000 } else { 200000 };
        let span = &words[..n];
        assert!(view.instruction_words_equal(0x1000, span).unwrap());
        let t = Instant::now();
        for _ in 0..iters {
            assert!(black_box(&view)
                .instruction_words_equal(black_box(0x1000), black_box(span))
                .unwrap());
        }
        println!("{} {} {}", n, iters, t.elapsed().as_nanos());
    }
}
