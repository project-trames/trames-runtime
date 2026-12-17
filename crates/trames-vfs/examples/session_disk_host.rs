// SPDX-License-Identifier: GPL-3.0-or-later
//! Interoperability step for tests/abi/guest/session_disk.py. Runs only
//! after the device owner has exited. Reopen via the production Hosted API.
use std::{env, fs};
use trames_vfs::Vfs;

fn main() -> Result<(), Box<dyn std::error::Error>> {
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
