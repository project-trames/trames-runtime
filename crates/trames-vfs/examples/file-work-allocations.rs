// SPDX-License-Identifier: GPL-3.0-or-later
//! Count allocation requests for one warm, single-threaded file operation.
//! cargo run -p trames-vfs --example file-work-allocations --locked
//! Excludes process setup, wall time, allocator overhead and resident size.
//! The default GlobalAlloc realloc counts a new request and an old release.

use std::{
    alloc::{GlobalAlloc, Layout, System},
    hint::black_box,
    sync::atomic::{AtomicUsize, Ordering::Relaxed},
};
use trames_vfs::{FileCommand, FileCopy, FileOutcome, FileTarget, FileWork, Vfs};

struct Count;
static ALLOCS: AtomicUsize = AtomicUsize::new(0);
static FREES: AtomicUsize = AtomicUsize::new(0);
static BYTES: AtomicUsize = AtomicUsize::new(0);
#[global_allocator]
static HEAP: Count = Count;

// SAFETY: forward the original address and layout to System. Counter updates
// never allocate, acquire a lock, call into the VFS or format output.
unsafe impl GlobalAlloc for Count {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        ALLOCS.fetch_add(1, Relaxed);
        BYTES.fetch_add(l.size(), Relaxed);
        unsafe { System.alloc(l) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        FREES.fetch_add(1, Relaxed);
        unsafe { System.dealloc(p, l) }
    }
}

fn snap() -> [usize; 3] {
    [
        ALLOCS.load(Relaxed),
        BYTES.load(Relaxed),
        FREES.load(Relaxed),
    ]
}

fn count<R>(name: &str, mut f: impl FnMut() -> R) {
    for _ in 0..4 {
        drop(black_box(f()));
    }
    let before = snap();
    for _ in 0..32 {
        drop(black_box(f()));
    }
    let after = snap();
    println!(
        "{name},{},{},{}",
        (after[0] - before[0]) as f64 / 32.,
        (after[1] - before[1]) as f64 / 32.,
        (after[2] - before[2]) as f64 / 32.
    );
}

fn main() {
    let mut v = Vfs::default();
    let a = v.memfd_create(b"a", 0).unwrap();
    let b = v.memfd_create(b"b", 0).unwrap();
    v.write(a, b"xy").unwrap();
    v.write(b, b"--").unwrap();
    let files = v.shared_files();
    let file = |n| files.lookup(n).unwrap().unwrap().file_target().unwrap();
    let src = file(a);
    let dst = file(b);
    let paths = v.path_queries();
    println!("name,allocations,requested_bytes,frees");
    count("clone-two", || (src.clone(), dst.clone()));
    count("lookup-two", || {
        (
            files.transfer_file(a).unwrap(),
            files.transfer_file(b).unwrap(),
        )
    });
    count("new-query", || v.path_queries());
    count("retain-query", || paths.retain_context());
    let read = || FileCommand::Read {
        count: 1,
        offset: Some(0),
    };
    let copy = |count| FileCommand::Copy {
        input: src.clone(),
        transfer: Box::new(FileCopy::new(Some(0), Some(0), count, true)),
    };
    let work = |file: &FileTarget, cmd| FileWork::new(&paths, file.clone(), cmd);
    let run = |w: FileWork| {
        let FileOutcome::Complete(r) = w.run() else {
            panic!("expected inline completion")
        };
        r.result.unwrap()
    };
    count("stat-build-run", || run(work(&src, FileCommand::Stat)));
    count("read-build", || work(&src, read()));
    count("read-build-run", || run(work(&src, read())));
    count("copy-command", || copy(1));
    count("copy-build", || work(&dst, copy(1)));
    count("copy-build-run-0", || run(work(&dst, copy(0))));
    assert_eq!(v.pread(b, 2, 0).unwrap(), b"--");
    count("copy-build-run-1", || run(work(&dst, copy(1))));
    assert_eq!(v.pread(b, 2, 0).unwrap(), b"x-");
}
