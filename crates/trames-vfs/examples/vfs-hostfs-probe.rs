// SPDX-License-Identifier: GPL-3.0-or-later
//! Short syscall-count probe, separate from the fixed-work timing executable.
#![recursion_limit = "512"]
use std::{
    hint::black_box,
    time::{SystemTime, UNIX_EPOCH},
};
use trames_vfs::Vfs;
fn main() {
    let root = std::env::temp_dir().join(format!(
        "trames-hostfs-probe-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let mut native = root.clone();
    let mut path = String::from("/host");
    for n in 0..8 {
        native.push(format!("d{n}"));
        path.push_str(&format!("/d{n}"));
    }
    std::fs::create_dir_all(&native).unwrap();
    std::fs::write(native.join("file"), b"probe").unwrap();
    path.push_str("/file");
    let mut v = Vfs::default();
    v.mkdir_at(-100, b"/host", 0o755).unwrap();
    v.mount_host(b"/host", &root, true).unwrap();
    for _ in 0..1000 {
        black_box(v.stat_at(-100, path.as_bytes()).unwrap());
    }
    for _ in 0..1000 {
        let fd = v.open_at(-100, path.as_bytes(), 0, 0).unwrap();
        v.close(fd).unwrap();
    }
    drop(v);
    std::fs::remove_dir_all(root).unwrap();
    println!("PASS stat=1000 open_close=1000 depth=8");
}
