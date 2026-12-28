// SPDX-License-Identifier: GPL-3.0-or-later
//! Android policy for the standalone JIT test Activity.
use trames_vfs::{Vfs, AT_FDCWD};

pub(crate) fn boot_timeouts(vfs: &mut Vfs) -> Result<(), String> {
    const PATH: &[u8] = b"/run/trames-android/waydroid.prop";
    let result = (|| {
        let fd = vfs.open_at(AT_FDCWD, PATH, 0, 0)?;
        let mut properties = Vec::new();
        let read = (|| {
            loop {
                let bytes = vfs.read(fd, 4096)?;
                if bytes.is_empty() {
                    break;
                }
                properties.extend(bytes);
                if properties.len() > 65536 {
                    return Err(trames_vfs::Errno(27));
                }
            }
            Ok(())
        })();
        let closed = vfs.close(fd);
        read?;
        closed?;
        if properties
            .split(|b| *b == b'\n')
            .any(|line| line.split(|b| *b == b'=').next() == Some(b"ro.hw_timeout_multiplier"))
        {
            return Ok(());
        }
        // Original Android 13 ActiveServices uses 20s * this multiplier. Real
        // iPad traces show runnable SystemUI initialization exceeding 20s.
        // Use Android's own slow-hardware policy, never scaled guest clocks,
        // synthetic responsiveness or a host scheduler/coordinator workaround.
        let fd = vfs.open_at(AT_FDCWD, PATH, 1 | 0x400, 0)?;
        let bytes = b"\nro.hw_timeout_multiplier=5\n";
        let written = vfs.write(fd, bytes);
        let closed = vfs.close(fd);
        if written? != bytes.len() {
            return Err(trames_vfs::Errno(5));
        }
        closed
    })();
    result.map_err(|e| format!("configure Android boot timeouts: {e}"))
}
