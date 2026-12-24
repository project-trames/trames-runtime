// SPDX-License-Identifier: GPL-3.0-or-later
//! Compare live allocation requests after reopen and overlay mount, excluding
//! allocator rounding, host page cache and the cost of preparing the image.
use std::{
    alloc::{GlobalAlloc, Layout, System},
    sync::atomic::{AtomicIsize, Ordering::Relaxed},
    time::Instant,
};
use trames_vfs::{DiskOptions, Errno, Vfs};
struct Counter;
static LIVE: AtomicIsize = AtomicIsize::new(0);
#[global_allocator]
static ALLOCATOR: Counter = Counter;
// SAFETY: allocations and their original layouts go directly to System.
unsafe impl GlobalAlloc for Counter {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(l) };
        if !p.is_null() {
            LIVE.fetch_add(l.size() as isize, Relaxed);
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        LIVE.fetch_sub(l.size() as isize, Relaxed);
        unsafe { System.dealloc(p, l) }
    }
}
fn main() {
    let dir = std::env::temp_dir().join(format!("trames-vfs-residency-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let open = || Vfs::open_disk(&dir, DiskOptions::default()).unwrap();
    let mut v = open();
    let root = format!("/{:0119}", 1);
    v.populate_staged::<_, Errno>(|v| {
        for d in ["/merged", "/work", "/upper", &root] {
            v.mkdir_at(-100, d.as_bytes(), 0o755)?;
        }
        for i in 0..2150 {
            let path = format!("{root}/{:048}/{:015}", i % 339, i);
            v.import_file(path.as_bytes(), vec![42])?;
            if i < 566 {
                v.link_at(
                    -100,
                    path.as_bytes(),
                    -100,
                    format!("{root}/h{:062}", i).as_bytes(),
                )?;
            }
            if i < 133 {
                v.symlink_at(
                    b"some/fake/file/target",
                    -100,
                    format!("{root}/s{:062}", i).as_bytes(),
                )?;
            }
        }
        Ok(())
    })
    .unwrap();
    drop(v);
    let opt = format!("lowerdir={root},upperdir=/upper,workdir=/work,index=off");
    let paths: Vec<_> = (0..250)
        .map(|i| format!("/merged/{:048}/{:015}", i % 339, i))
        .collect();
    for run in 0..6 {
        let before = LIVE.load(Relaxed);
        let start = Instant::now();
        let mut v = open();
        let opened = start.elapsed();
        let disk = LIVE.load(Relaxed) - before;
        let start = Instant::now();
        v.mount(
            Some(b"overlay"),
            b"/merged",
            Some(b"overlay"),
            0,
            Some(opt.as_bytes()),
        )
        .unwrap();
        let mounted = start.elapsed();
        let overlay = LIVE.load(Relaxed) - before - disk;
        let scan = || {
            let start = Instant::now();
            for p in &paths {
                std::hint::black_box(v.stat_at(-100, p.as_bytes()).unwrap());
            }
            start.elapsed()
        };
        let first = scan();
        let hot = scan();
        if run == 5 {
            for path in [b"/".as_slice(), b"/merged"] {
                println!("{:?}", v.namespace_residency(path).unwrap());
            }
        }
        println!("disk={disk} overlay={overlay} open={opened:?} mount={mounted:?} first={first:?} repeat={hot:?}");
    }
    std::fs::remove_dir_all(dir).unwrap();
}
