// SPDX-License-Identifier: GPL-3.0-or-later
//! Run inside an isolated Guest with a persistent root, not tmpfs. Use identical
//! starting images for each run. A large cold namespace amplifies manifest costs.
//! Leave file data dirty so automatic WAL compaction has to join writeback.
use std::{fs, io::Write, time::Instant};

fn main() -> std::io::Result<()> {
    const FILES: usize = 3200;
    let root = format!("/var/tmp/qa-dpkg-{}", std::process::id());
    fs::create_dir(&root)?;
    let start = Instant::now();
    for i in 0..FILES {
        if i % 800 == 0 {
            println!("create {i} {:?}", start.elapsed());
        }
        fs::File::create_new(format!("{root}/{i}.dpkg-new"))?.write_all(&[0x20; 8192])?;
    }
    for i in 0..FILES {
        if i % 400 == 0 {
            println!("remove {i} {:?}", start.elapsed());
        }
        fs::remove_file(format!("{root}/{i}.dpkg-new"))?;
    }
    fs::remove_dir(root)?;
    println!("complete {:?}", start.elapsed());
    Ok(())
}
