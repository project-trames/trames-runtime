// SPDX-License-Identifier: GPL-3.0-or-later
//! Actual driver recording, with Rust allocation counting confined to one warm
//! caller. Driver C allocations are outside this Rust-transport measurement.
use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
    hint::black_box,
    time::Instant,
};
use trames_memory::{Memory, Permissions};
use trames_vulkan::{Backend, Invocation};
struct Allocator;
thread_local! {static ACTIVE:Cell<bool>=const{Cell::new(false)};static ALLOCS:Cell<u64>=const{Cell::new(0)};}
fn allocation() {
    if ACTIVE.try_with(Cell::get).unwrap_or(false) {
        ALLOCS.with(|n| n.set(n.get() + 1));
    }
}
unsafe impl GlobalAlloc for Allocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        allocation();
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, p: *mut u8, layout: Layout) {
        unsafe { System.dealloc(p, layout) }
    }
    unsafe fn realloc(&self, p: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        allocation();
        unsafe { System.realloc(p, layout, size) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        allocation();
        unsafe { System.alloc_zeroed(layout) }
    }
}
#[global_allocator]
static ALLOCATOR: Allocator = Allocator;
fn wire(memory: &mut Memory, address: u64, words: &[u64]) {
    for (i, word) in words.iter().enumerate() {
        memory
            .write_array(address + i as u64 * 8, word.to_le_bytes())
            .unwrap();
    }
}
fn call(b: &mut Backend, m: &mut Memory, op: u64, args: &[u64]) {
    let mut words = [0; 16];
    words[..args.len()].copy_from_slice(args);
    wire(m, 0x1000, &words);
    assert_eq!(
        b.invoke(m, op, 0x1000, 128).unwrap(),
        Invocation::Complete(0)
    );
}
fn main() {
    let tape = std::env::args().nth(1).as_deref() == Some("tape");
    let mut b = Backend::new();
    let mut m = Memory::default();
    m.map(0x1000, 0x40000, Permissions::RW).unwrap();
    call(&mut b, &mut m, 1, &[0x2000]);
    let instance = m.read_u64(0x2000).unwrap();
    m.write_array(0x2100, 1u32.to_le_bytes()).unwrap();
    call(&mut b, &mut m, 3, &[instance, 0x2100, 0x2000]);
    let physical = m.read_u64(0x2000).unwrap();
    call(&mut b, &mut m, 6, &[physical, 0x2100, 0x2200]);
    let families = u32::from_le_bytes(m.read_array(0x2100).unwrap());
    let family = (0..families)
        .find(|i| u32::from_le_bytes(m.read_array(0x2200 + u64::from(*i) * 24).unwrap()) & 2 != 0)
        .unwrap();
    call(&mut b, &mut m, 8, &[physical, u64::from(family), 0x2000]);
    let dev = m.read_u64(0x2000).unwrap();
    call(&mut b, &mut m, 34, &[dev, u64::from(family), 2, 0x2000]);
    let pool = m.read_u64(0x2000).unwrap();
    call(&mut b, &mut m, 36, &[dev, pool, 0x2000]);
    let cmd = m.read_u64(0x2000).unwrap();
    call(&mut b, &mut m, 38, &[dev, cmd, 0]);
    let viewport = [0f32, 0., 64., 64., 0., 1.];
    let mut frames = Vec::new();
    let batch = if tape { 1024 } else { 64 };
    for _ in 0..batch {
        if tape {
            frames.extend([75 | (3 << 16) | (7 << 32), dev, cmd, 32]);
            for pair in viewport.chunks_exact(2) {
                frames.push(u64::from(pair[0].to_bits()) | (u64::from(pair[1].to_bits()) << 32));
            }
        } else {
            let mut row = [0; 17];
            row[..4].copy_from_slice(&[75, dev, cmd, 8]);
            frames.extend(row);
        }
    }
    wire(&mut m, 0x10000, &frames);
    let mut payload = vec![0; 32];
    for (i, v) in viewport.iter().enumerate() {
        payload[8 + i * 4..12 + i * 4].copy_from_slice(&v.to_le_bytes());
    }
    m.write(0x30000, &payload).unwrap();
    let op = if tape { 277 } else { 276 };
    let args = if tape {
        [dev, cmd, 0x10000, frames.len() as u64, 0, 0]
    } else {
        [dev, cmd, 0x10000, batch as u64, 0x30000, 32]
    };
    let mut header = [0; 16];
    header[..6].copy_from_slice(&args);
    wire(&mut m, 0x1000, &header);
    let size = if tape { 32 } else { 128 };
    for _ in 0..2 {
        assert_eq!(
            b.invoke(&mut m, op, 0x1000, size).unwrap(),
            Invocation::Complete(0)
        );
    }
    let repetitions = 65536 / batch;
    // Timing runs without counters enabled. Allocation counting is a separate pass.
    let start = Instant::now();
    for _ in 0..repetitions {
        assert_eq!(
            black_box(b.invoke(&mut m, op, 0x1000, size).unwrap()),
            Invocation::Complete(0)
        );
    }
    let ns = start.elapsed().as_nanos() as f64 / 65536.;
    ALLOCS.with(|n| n.set(0));
    ACTIVE.with(|a| a.set(true));
    for _ in 0..4 {
        assert_eq!(
            b.invoke(&mut m, op, 0x1000, size).unwrap(),
            Invocation::Complete(0)
        );
    }
    ACTIVE.with(|a| a.set(false));
    let allocations = ALLOCS.with(Cell::get);
    if tape {
        assert_eq!(
            allocations, 0,
            "warm owned viewport tape must allocate no Rust heap storage"
        );
    }
    println!("{{\"tape\":{tape},\"commands_per_batch\":{batch},\"rust_allocations_per_batch\":{},\"ns_per_command\":{ns},\"wire_bytes_per_command\":{}}}",allocations as f64/4.,if tape{56.}else{136.+32./64.});
    call(&mut b, &mut m, 39, &[dev, cmd]);
}
