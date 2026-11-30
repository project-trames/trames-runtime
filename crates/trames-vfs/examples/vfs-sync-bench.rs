// SPDX-License-Identifier: GPL-3.0-or-later
//! Cold durability costs, separate from the frozen M1–M5 comparison executable.
#![recursion_limit = "512"]
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use trames_vfs::{DiskOptions, Errno, Vfs};
const CWD: i32 = -100;
fn report(label: &str, start: Instant) {
    println!("{label} seconds={:.9}", start.elapsed().as_secs_f64());
}
fn main() {
    let root = std::env::temp_dir().join(format!(
        "trames-sync-bench-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let start = Instant::now();
    let mut v = Vfs::open_disk(&root, DiskOptions::default()).unwrap();
    v.populate_staged::<_, Errno>(|v| {
        for n in 0..20000 {
            let name = format!("/seed-{n:05}");
            let fd = v.open_at(CWD, name.as_bytes(), 0xc2, 0o600)?;
            v.close(fd)?;
        }
        Ok(())
    })
    .unwrap();
    report("SETUP_20000", start);
    let names: Vec<_> = (0..2000)
        .map(|n| format!("/created-{n:05}").into_bytes())
        .collect();
    let start = Instant::now();
    for name in &names {
        let fd = v.open_at(CWD, name, 0xc2, 0o600).unwrap();
        v.close(fd).unwrap();
    }
    report("CREATE_2000", start);
    let start = Instant::now();
    v.checkpoint().unwrap();
    report("CHECKPOINT_AFTER_CREATE", start);
    let payload = [0x5au8; 4096];
    let start = Instant::now();
    for name in &names {
        let fd = v.open_at(CWD, name, 2, 0).unwrap();
        assert_eq!(v.write(fd, &payload).unwrap(), payload.len());
        v.close(fd).unwrap();
    }
    report("WRITE_2000_4K", start);
    let start = Instant::now();
    v.sync().unwrap();
    report("SYNC_AFTER_WRITE", start);
    let start = Instant::now();
    for name in &names {
        v.unlink_at(CWD, name, false).unwrap();
    }
    report("UNLINK_2000", start);
    let start = Instant::now();
    drop(v);
    report("CLOSE_AFTER_UNLINK", start);
    let start = Instant::now();
    let reopened = Vfs::open_disk(&root, DiskOptions::default()).unwrap();
    assert!(reopened.stat_at(CWD, b"/seed-19999").is_ok());
    assert_eq!(reopened.stat_at(CWD, &names[1999]), Err(Errno(2)));
    drop(reopened);
    report("VERIFY_REOPEN", start);
    let start = Instant::now();
    std::fs::remove_dir_all(root).unwrap();
    report("HOST_CLEANUP", start);
}
