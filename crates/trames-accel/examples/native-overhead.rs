// SPDX-License-Identifier: GPL-3.0-or-later
//! Matched native entry overhead. No clock read inside the measured loop except
//! the optional production Registry diagnostic being compared.
use std::{hint::black_box, time::Instant};
use trames_accel::native::{Registry, INSTRUCTION, PROFILE};
use trames_memory::{CpuMemory, Memory, Permissions, PAGE_SIZE};
fn main() {
    let n = std::env::args()
        .nth(1)
        .map_or(2_000_000, |s| s.parse().unwrap());
    let mut memory = Memory::default();
    memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
    memory.map(0x4000, PAGE_SIZE, Permissions::RW).unwrap();
    for (i, word) in [
        0xd2800030u32,
        0xf2a00030,
        0xd2800071,
        INSTRUCTION,
        0xd65f03c0,
    ]
    .into_iter()
    .enumerate()
    {
        memory
            .write_array(0x1000 + i as u64 * 4, word.to_le_bytes())
            .unwrap();
    }
    memory.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
    let mut registry = Registry::default();
    let mut worker = memory.parallel_view(&mut Default::default()).unwrap();
    for _ in 0..1000 {
        black_box(
            registry
                .invoke(&mut worker, 0x100c, PROFILE, 3, [0x4000, 7, 8])
                .unwrap(),
        );
    }
    let began = Instant::now();
    for _ in 0..n {
        black_box(
            registry
                .invoke(&mut worker, 0x100c, PROFILE, 3, [0x4000, 7, 8])
                .unwrap(),
        );
    }
    println!("{{\"case\":\"native-memset8\",\"calls\":{n},\"ns_per_call\":{},\"registry_bytes\":{},\"diagnostic_ns\":{}}}",began.elapsed().as_nanos() as f64 / n as f64,std::mem::size_of::<Registry>(),registry.metrics.nanoseconds);
    assert_eq!(worker.read_array::<8>(0x4000).unwrap(), [7; 8]);
}
