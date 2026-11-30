// SPDX-License-Identifier: GPL-3.0-or-later
//! Manual fixed-work VFS benchmarks. Setup/validation/teardown are not timed.
//! Run cases in separate processes, with TMPDIR on the intended local volume.
//! --allocations is a separate diagnostic run, never a timing comparator.
#![recursion_limit = "512"]
use std::{
    alloc::{GlobalAlloc, Layout, System},
    hint::black_box,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Barrier,
    },
    time::Instant,
};
use trames_vfs::{DiskOptions, Errno, Vfs};

const CWD: i32 = -100;
const SEED: usize = 20_000;
const CREATE: usize = 2_000;
const RENAME: usize = 1_000;
const LOOKUPS: usize = 200_000;
const READS: usize = 200_000;
const DEEP: usize = 50_000;
const BLOCK: usize = 4096;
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

struct Temp(PathBuf);
impl Temp {
    fn new(label: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("trames-vfs-bench-{label}-{}", std::process::id()));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}
fn cpu_seconds() -> f64 {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::uninit();
    // SAFETY: successful getrusage initializes a complete native rusage.
    assert_eq!(
        unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) },
        0
    );
    let usage = unsafe { usage.assume_init() };
    usage.ru_utime.tv_sec as f64
        + usage.ru_utime.tv_usec as f64 / 1e6
        + usage.ru_stime.tv_sec as f64
        + usage.ru_stime.tv_usec as f64 / 1e6
}
struct Timer {
    start: Instant,
    cpu: f64,
    allocations: bool,
}
impl Timer {
    fn start(allocations: bool) -> Self {
        ALLOCS.store(0, Ordering::Relaxed);
        ALLOC_BYTES.store(0, Ordering::Relaxed);
        COUNT.store(allocations, Ordering::Relaxed);
        Self {
            start: Instant::now(),
            cpu: cpu_seconds(),
            allocations,
        }
    }
    fn finish(self, case: &str, operations: usize, workers: usize, checksum: u64) {
        let seconds = self.start.elapsed().as_secs_f64();
        let cpu = cpu_seconds() - self.cpu;
        COUNT.store(false, Ordering::Relaxed);
        println!("{case} operations={operations} workers={workers} seconds={seconds:.9} cpu_seconds={cpu:.9} ops_per_second={:.3} allocations_enabled={} allocations={} allocated_bytes={} checksum={checksum}",
            operations as f64 / seconds, self.allocations, ALLOCS.load(Ordering::Relaxed), ALLOC_BYTES.load(Ordering::Relaxed));
    }
}
fn paths(prefix: &str, n: usize) -> Vec<Vec<u8>> {
    (0..n)
        .map(|i| format!("/{prefix}-{i:05}").into_bytes())
        .collect()
}
fn create(v: &mut Vfs, path: &[u8]) {
    let fd = v.open_at(CWD, path, 0xc2, 0o600).unwrap();
    v.close(fd).unwrap();
}
fn disk(temp: &Temp, seeded: bool) -> Vfs {
    let mut v = Vfs::open_disk(temp.0.join("store"), DiskOptions::default()).unwrap();
    if seeded {
        let names = paths("seed", SEED);
        v.populate_staged::<_, Errno>(|v| {
            for name in &names {
                create(v, name);
            }
            Ok(())
        })
        .unwrap();
        assert!(v.stat_at(CWD, &names[SEED - 1]).is_ok());
    }
    v
}
fn metadata(allocations: bool) {
    let temp = Temp::new("m1");
    let mut v = disk(&temp, true);
    let names = paths("created", CREATE);
    let renamed = paths("renamed", RENAME);
    let timer = Timer::start(allocations);
    for name in &names {
        create(&mut v, name);
    }
    for i in 0..RENAME {
        v.rename_at(CWD, &names[i], CWD, &renamed[i], 0).unwrap();
    }
    for (i, name) in names.iter().enumerate() {
        v.unlink_at(CWD, if i < RENAME { &renamed[i] } else { name }, false)
            .unwrap();
    }
    timer.finish("M1", CREATE * 2 + RENAME, 1, CREATE as u64);
    for name in names.iter().chain(&renamed) {
        assert_eq!(v.stat_at(CWD, name), Err(Errno(2)));
    }
    let dirs = paths("directory", 1000);
    let timer = Timer::start(allocations);
    for path in &dirs {
        v.mkdir_at(CWD, path, 0o700).unwrap();
    }
    for path in &dirs {
        v.unlink_at(CWD, path, true).unwrap();
    }
    timer.finish("M1_DIR", dirs.len() * 2, 1, dirs.len() as u64);
    let path = b"/seed-19999";
    let timer = Timer::start(allocations);
    for _ in 0..LOOKUPS {
        black_box(v.stat_at(CWD, path).unwrap());
    }
    timer.finish("M1_STAT", LOOKUPS, 1, SEED as u64);
    v.sync().unwrap();
    drop(v);
    let reopened = disk(&temp, false);
    assert!(reopened.stat_at(CWD, path).is_ok());
    assert_eq!(reopened.stat_at(CWD, &names[CREATE - 1]), Err(Errno(2)));
}
fn host_tree(depth: usize, label: &str) -> (Temp, Vfs, Vec<u8>) {
    let temp = Temp::new(label);
    let mut directory = temp.0.join("host");
    let mut path = String::from("/host");
    for i in 0..depth {
        directory.push(format!("d{i}"));
        path.push_str(&format!("/d{i}"));
    }
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(directory.join("file"), b"host-payload").unwrap();
    path.push_str("/file");
    let mut v = Vfs::default();
    v.mkdir_at(CWD, b"/host", 0o755).unwrap();
    v.mount_host(b"/host", temp.0.join("host"), true).unwrap();
    assert!(v.stat_at(CWD, path.as_bytes()).is_ok());
    (temp, v, path.into_bytes())
}
fn host_stat(allocations: bool) {
    let (_temp, v, path) = host_tree(4, "m2");
    for workers in [1, 4] {
        let barrier = Arc::new(Barrier::new(workers + 1));
        let mut threads = Vec::with_capacity(workers);
        for _ in 0..workers {
            let view = v.clone();
            let path = path.clone();
            let barrier = barrier.clone();
            threads.push(std::thread::spawn(move || {
                for _ in 0..32 {
                    black_box(view.stat_at(CWD, &path).unwrap());
                }
                barrier.wait();
                barrier.wait();
                for _ in 0..LOOKUPS {
                    black_box(view.stat_at(CWD, &path).unwrap());
                }
                barrier.wait();
            }));
        }
        // Ready/start/completion barriers exclude thread launch, warmup and
        // teardown from timing; every clone shares the original host filesystem.
        barrier.wait();
        let timer = Timer::start(allocations);
        barrier.wait();
        barrier.wait();
        timer.finish(
            "M2",
            LOOKUPS * workers,
            workers,
            LOOKUPS as u64 * workers as u64,
        );
        for thread in threads {
            thread.join().unwrap();
        }
    }
}
fn cached_read(allocations: bool) {
    let temp = Temp::new("m3");
    let mut v = disk(&temp, false);
    let mut payload = vec![0; 1024 * BLOCK];
    for (i, bytes) in payload.chunks_exact_mut(BLOCK).enumerate() {
        bytes.fill((i % 251) as u8);
    }
    v.import_file(b"/data", payload).unwrap();
    let fd = v.open_at(CWD, b"/data", 0, 0).unwrap();
    for i in 0..1024 {
        assert_eq!(v.pread(fd, BLOCK, (i * BLOCK) as u64).unwrap().len(), BLOCK);
    }
    for mode in ["M3_READ", "M3_PREAD"] {
        v.seek(fd, 0, 0).unwrap();
        let mut checksum = 0u64;
        let timer = Timer::start(allocations);
        for i in 0..READS {
            let index = if mode == "M3_READ" {
                i % 1024
            } else {
                (i * 1031) % 1024
            };
            if mode == "M3_READ" && i != 0 && index == 0 {
                v.seek(fd, 0, 0).unwrap();
            }
            let bytes = if mode == "M3_READ" {
                v.read(fd, BLOCK).unwrap()
            } else {
                v.pread(fd, BLOCK, (index * BLOCK) as u64).unwrap()
            };
            assert_eq!(bytes.len(), BLOCK);
            assert_eq!(bytes[0], (index % 251) as u8);
            assert_eq!(bytes[BLOCK - 1], bytes[0]);
            checksum = checksum.wrapping_add(u64::from(black_box(bytes[0])));
        }
        timer.finish(mode, READS, 1, checksum);
    }
    v.close(fd).unwrap();
}
fn create_write(allocations: bool) {
    let temp = Temp::new("m4");
    let mut v = disk(&temp, true);
    let names = paths("written", CREATE);
    let payload = [0x5a; BLOCK];
    let timer = Timer::start(allocations);
    for path in &names {
        let fd = v.open_at(CWD, path, 0xc1, 0o600).unwrap();
        assert_eq!(v.write(fd, &payload).unwrap(), BLOCK);
        v.close(fd).unwrap();
    }
    timer.finish("M4", CREATE, 1, (CREATE * BLOCK) as u64);
    v.sync().unwrap();
    drop(v);
    let mut reopened = disk(&temp, false);
    for path in [&names[0], &names[CREATE - 1]] {
        let fd = reopened.open_at(CWD, path, 0, 0).unwrap();
        assert_eq!(reopened.read(fd, BLOCK).unwrap(), payload);
        reopened.close(fd).unwrap();
    }
}
fn deep(allocations: bool) {
    let (_temp, mut v, path) = host_tree(8, "m5");
    let timer = Timer::start(allocations);
    for _ in 0..DEEP {
        black_box(v.stat_at(CWD, &path).unwrap());
    }
    timer.finish("M5_STAT", DEEP, 1, DEEP as u64);
    let timer = Timer::start(allocations);
    for _ in 0..DEEP {
        let fd = v.open_at(CWD, &path, 0, 0).unwrap();
        v.close(fd).unwrap();
    }
    timer.finish("M5_OPEN", DEEP, 1, DEEP as u64);
}
fn main() {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let allocations = args.iter().any(|a| a == "--allocations");
    let case = args.first().map_or("all", String::as_str);
    // SAFETY: sysconf does not dereference caller memory.
    println!(
        "CONFIG host_page_bytes={} seed_files={SEED} timing_allocation_counter={allocations}",
        unsafe { libc::sysconf(libc::_SC_PAGESIZE) }
    );
    match case {
        "m1" => metadata(allocations),
        "m2" => host_stat(allocations),
        "m3" => cached_read(allocations),
        "m4" => create_write(allocations),
        "m5" => deep(allocations),
        "all" => {
            metadata(allocations);
            host_stat(allocations);
            cached_read(allocations);
            create_write(allocations);
            deep(allocations);
        }
        _ => panic!("expected m1/m2/m3/m4/m5/all [--allocations]"),
    }
}
