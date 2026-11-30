// SPDX-License-Identifier: GPL-3.0-or-later
//! Fixed-work guest syscall/copyout benchmark. --allocations is diagnostic only.
#![recursion_limit = "512"]
use std::{
    alloc::{GlobalAlloc, Layout, System},
    hint::black_box,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    time::Instant,
};
use trames_linux::DirectSyscalls;
use trames_memory::{Memory, Permissions, PAGE_SIZE};
use trames_vfs::Vfs;
static COUNT: AtomicBool = AtomicBool::new(false);
static ALLOCS: AtomicU64 = AtomicU64::new(0);
static ALLOC_BYTES: AtomicU64 = AtomicU64::new(0);
struct Allocator;
// SAFETY: allocation ownership and layouts are forwarded unchanged to System.
unsafe impl GlobalAlloc for Allocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if COUNT.load(Ordering::Relaxed) {
            ALLOCS.fetch_add(1, Ordering::Relaxed);
            ALLOC_BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
        }
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        unsafe { System.dealloc(pointer, layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        if COUNT.load(Ordering::Relaxed) {
            ALLOCS.fetch_add(1, Ordering::Relaxed);
            ALLOC_BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
        }
        unsafe { System.alloc_zeroed(layout) }
    }
    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        if COUNT.load(Ordering::Relaxed) {
            ALLOCS.fetch_add(1, Ordering::Relaxed);
            ALLOC_BYTES.fetch_add(size as u64, Ordering::Relaxed);
        }
        unsafe { System.realloc(pointer, layout, size) }
    }
}
#[global_allocator]
static ALLOCATOR: Allocator = Allocator;

fn main() {
    let allocations = std::env::args().any(|arg| arg == "--allocations");
    let root = std::env::temp_dir().join(format!("trames-file-hot-{}", std::process::id()));
    let mut v = Vfs::open_disk(&root, Default::default()).unwrap();
    let input: Vec<u8> = (0..4 * 1024 * 1024).map(|i| i as u8).collect();
    v.import_file(b"/data", input).unwrap();
    let fd = v.open_at(-100, b"/data", 0, 0).unwrap();
    let mut epoch = trames_vfs::FileEpoch::default();
    let direct = DirectSyscalls::new(v.direct_descriptors())
        .with_files(epoch.capture(&v, true))
        .with_resources(v.descriptor_factory())
        .with_paths(v.path_queries());
    let mut memory = Memory::default();
    memory.map(0x10000, PAGE_SIZE, Permissions::RW).unwrap();
    // Identical cold admission and cache warm-up in both arms.
    for _ in 0..1024 {
        assert_eq!(
            direct.invoke_file(67, [fd as u64, 0x10000, 4096, 0, 0, 0], &mut memory),
            Some(Ok(4096))
        );
    }
    for (name, number) in [("DIRECT_PREAD", 67), ("DIRECT_READ", 63)] {
        assert_eq!(
            direct.invoke_file(62, [fd as u64, 0, 0, 0, 0, 0], &mut memory),
            Some(Ok(0))
        );
        ALLOCS.store(0, Ordering::Relaxed);
        ALLOC_BYTES.store(0, Ordering::Relaxed);
        COUNT.store(allocations, Ordering::Relaxed);
        let start = Instant::now();
        for i in 0..200_000u64 {
            if number == 63 && i != 0 && i % 1024 == 0 {
                assert_eq!(
                    direct.invoke_file(62, [fd as u64, 0, 0, 0, 0, 0], &mut memory),
                    Some(Ok(0))
                );
            }
            let offset = ((i.wrapping_mul(7919)) % 1024) * 4096;
            assert_eq!(
                black_box(direct.invoke_file(
                    number,
                    [fd as u64, 0x10000, 4096, offset, 0, 0],
                    &mut memory
                )),
                Some(Ok(4096))
            );
        }
        let seconds = start.elapsed().as_secs_f64();
        COUNT.store(false, Ordering::Relaxed);
        let mut bytes = [0; 4096];
        memory.read(0x10000, &mut bytes).unwrap();
        assert!(bytes.iter().enumerate().all(|(i, &b)| b == i as u8));
        println!("{name} operations=200000 workers=1 seconds={seconds:.9} ops_per_second={:.3} allocations_enabled={allocations} allocations={} allocated_bytes={} checksum={}",200000.0/seconds,ALLOCS.load(Ordering::Relaxed),ALLOC_BYTES.load(Ordering::Relaxed),bytes.iter().map(|&b|b as u64).sum::<u64>());
    }
    drop(direct);
    epoch.finish();
    drop(v);
    std::fs::remove_dir_all(root).unwrap();
}
