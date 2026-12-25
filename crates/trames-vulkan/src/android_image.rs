// SPDX-License-Identifier: GPL-3.0-or-later
//! The Gralloc ABI and file ownership rules are common to both deployments.
//! Only allocation and CPU synchronization depend on the display device.
use alloc::sync::Arc;
use trames_graphics::{Format, Image, ImageFds};
use trames_memory::{Access, MemoryError};

pub(crate) fn invoke(
    memory: &mut dyn crate::Buffers,
    op: u64,
    a: [u64; 16],
    files: Option<&dyn ImageFds>,
    allocate: impl FnOnce(Format, u32, u32) -> trames_shared::io::Result<Arc<dyn Image>>,
) -> Result<i32, MemoryError> {
    const INVALID_HANDLE: i32 = -1000072003;
    const FORMAT_NOT_SUPPORTED: i32 = -11;
    const OUT_OF_HOST_MEMORY: i32 = -1;
    const OUT_OF_DEVICE_MEMORY: i32 = -2;
    const MEMORY_MAP_FAILED: i32 = -5;
    let Some(files) = files else {
        return Ok(INVALID_HANDLE);
    };
    let (fd, info, out) = if op == 272 {
        memory.check(a[3], 48, Access::Write)?;
        let (Ok(format), Ok(width), Ok(height)) = (
            u32::try_from(a[0]),
            u32::try_from(a[1]),
            u32::try_from(a[2]),
        ) else {
            return Ok(FORMAT_NOT_SUPPORTED);
        };
        let Some(format) = Format::from_vk(format) else {
            return Ok(FORMAT_NOT_SUPPORTED);
        };
        let Ok(image) = allocate(format, width, height) else {
            return Ok(OUT_OF_DEVICE_MEMORY);
        };
        let info = image.info();
        let Ok(fd) = files.insert(image) else {
            return Ok(OUT_OF_HOST_MEMORY);
        };
        (fd, info, a[3])
    } else {
        let Ok(fd) = u32::try_from(a[0]) else {
            return Ok(INVALID_HANDLE);
        };
        let Ok(image) = files.lookup(fd) else {
            return Ok(INVALID_HANDLE);
        };
        if op == 274 {
            return Ok(if image.cpu_access(a[1] != 0).is_ok() {
                0
            } else {
                MEMORY_MAP_FAILED
            });
        }
        (fd, image.info(), a[1])
    };
    let values = [
        fd as u64,
        info.width as u64,
        info.height as u64,
        info.format as u64,
        info.pitch,
        info.size,
    ];
    if let Err(e) = memory.write(out, values.map(u64::to_le_bytes).as_flattened()) {
        if op == 272 {
            files.close(fd);
        }
        return Err(e);
    }
    Ok(0)
}
