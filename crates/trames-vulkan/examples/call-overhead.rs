// SPDX-License-Identifier: GPL-3.0-or-later
//! Context and immutable property call overhead, using the original backend.
use std::{hint::black_box, time::Instant};
use trames_memory::{Memory, Permissions};
use trames_vulkan::{Backend, Context, Invocation};
fn call(backend: &mut Backend, memory: &mut Memory, operation: u64, args: &[u64]) {
    let mut packet = [0; 128];
    for (i, word) in args.iter().enumerate() {
        packet[i * 8..i * 8 + 8].copy_from_slice(&word.to_le_bytes());
    }
    memory.write(0x1000, &packet).unwrap();
    assert_eq!(
        backend.invoke(memory, operation, 0x1000, 128).unwrap(),
        Invocation::Complete(0)
    );
}
fn main() {
    let n: u64 = std::env::args()
        .nth(1)
        .map_or(1_000_000, |s| s.parse().unwrap());
    let context = Context::new(Backend::new());
    for _ in 0..1000 {
        drop(black_box(context.try_lock().unwrap()));
    }
    let began = Instant::now();
    for _ in 0..n {
        drop(black_box(context.try_lock().unwrap()));
    }
    println!(
        "{{\"case\":\"context-uncontended\",\"calls\":{n},\"ns_per_call\":{}}}",
        began.elapsed().as_nanos() as f64 / n as f64
    );
    if std::env::var_os("TRAMES_BENCH_PHYSICAL").is_none() {
        return;
    }
    let mut backend = Backend::new();
    let mut memory = Memory::default();
    memory.map(0x1000, 0x4000, Permissions::RW).unwrap();
    let began = Instant::now();
    call(&mut backend, &mut memory, 1, &[0x2000, 0]);
    let instance = memory.read_u64(0x2000).unwrap();
    memory.write_array(0x2100, 1u32.to_le_bytes()).unwrap();
    call(&mut backend, &mut memory, 3, &[instance, 0x2100, 0x2000]);
    let physical = memory.read_u64(0x2000).unwrap();
    println!(
        "{{\"case\":\"physical-init\",\"ns\":{}}}",
        began.elapsed().as_nanos()
    );
    for operation in [4, 5, 7] {
        for _ in 0..100 {
            call(&mut backend, &mut memory, operation, &[physical, 0x3000]);
        }
        let n = n / 10;
        let began = Instant::now();
        for _ in 0..n {
            call(&mut backend, &mut memory, operation, &[physical, 0x3000]);
        }
        println!(
            "{{\"case\":\"physical-op{operation}\",\"calls\":{n},\"ns_per_call\":{}}}",
            began.elapsed().as_nanos() as f64 / n as f64
        );
    }
}
