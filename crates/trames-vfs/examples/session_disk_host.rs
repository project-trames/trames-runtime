// SPDX-License-Identifier: GPL-3.0-or-later
//! Interoperability step for tests/abi/guest/session_disk.py. Runs only
//! after the device owner has exited. Reopen via the production Hosted API.
use std::{env, fs};
use trames_vfs::Vfs;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    if env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--reservation")) {
        let [_, _, disk, probe]: [_; 4] = env::args_os()
            .collect::<Vec<_>>()
            .try_into()
            .map_err(|_| "usage: session_disk_host --reservation TEST_STORE TARGET_PROBE")?;
        // Only operate on a copy of the hold-phase test volume. Read via the
        // Hosted export API before replacing the executable for another ISA.
        let mut vfs = Vfs::open_disk(disk, Default::default())?;
        let mut bytes = Vec::new();
        vfs.export_writer(b"/tmp/extents", &mut bytes)?;
        if bytes != b"prefix" {
            return Err("unexpected visible bytes in reserved file".into());
        }
        let image = fs::read(probe)?;
        if !image.starts_with(b"\x7fELF") {
            return Err("expected ELF test program".into());
        }
        let fd = vfs.open_at(trames_vfs::AT_FDCWD, b"/probe", 0x201, 0)?;
        let mut rest = image.as_slice();
        while !rest.is_empty() {
            let n = vfs.write(fd, rest)?;
            if n == 0 {
                return Err("short probe write".into());
            }
            rest = &rest[n..];
        }
        vfs.close(fd)?;
        vfs.sync()?;
        println!("Hosted exported exactly six bytes and updated /probe");
        return Ok(());
    }
    let [_, disk, reference]: [_; 3] = env::args_os()
        .collect::<Vec<_>>()
        .try_into()
        .map_err(|_| "usage: session_disk_host STORE APKINDEX")?;
    let mut vfs = Vfs::open_disk(disk, Default::default())?;
    let mut downloaded = Vec::new();
    vfs.export_writer(b"/persist/index.gz", &mut downloaded)?;
    if downloaded != fs::read(reference)? {
        return Err("downloaded bytes differ".into());
    }
    vfs.import_reader(b"/persist/hosted.gz", &mut downloaded.as_slice(), false)?;
    vfs.sync()?;
    println!("Hosted verified and imported {} bytes", downloaded.len());
    Ok(())
}
