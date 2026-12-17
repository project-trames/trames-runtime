// SPDX-License-Identifier: GPL-3.0-or-later
//! Materialize just the holes in a private sparse file. The caller owns
//! the file's resize transaction and publishes its logical EOF separately.
use super::fs::FileExt;
use std::{fs::File, io, mem::size_of, os::windows::io::AsRawHandle};
use windows_sys::Win32::{
    Foundation::ERROR_MORE_DATA,
    System::{
        Ioctl::{FILE_ALLOCATED_RANGE_BUFFER as Range, FSCTL_QUERY_ALLOCATED_RANGES},
        IO::DeviceIoControl,
    },
};

// NTFS can round the request out to allocation boundaries. Never use the
// returned end as a write offset without clipping it to the caller's range.
fn holes(
    file: &File,
    mut at: u64,
    end: u64,
    mut visit: impl FnMut(u64, u64) -> io::Result<()>,
) -> io::Result<()> {
    let mut ranges = [Range::default(); 64];
    while at < end {
        let query = Range {
            FileOffset: at as i64,
            Length: (end - at) as i64,
        };
        let mut bytes = 0;
        // SAFETY: synchronous retained handle, a complete input record and
        // initialized, aligned output records valid until the call returns.
        let ok = unsafe {
            DeviceIoControl(
                file.as_raw_handle(),
                FSCTL_QUERY_ALLOCATED_RANGES,
                (&raw const query).cast(),
                size_of::<Range>() as u32,
                ranges.as_mut_ptr().cast(),
                size_of_val(&ranges) as u32,
                &mut bytes,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() != Some(ERROR_MORE_DATA as i32) {
                return Err(err);
            }
        }
        let bytes = bytes as usize;
        if bytes > size_of_val(&ranges) || !bytes.is_multiple_of(size_of::<Range>()) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let before = at;
        for r in &ranges[..bytes / size_of::<Range>()] {
            if r.FileOffset < 0 || r.Length <= 0 {
                return Err(io::ErrorKind::InvalidData.into());
            }
            let start = r.FileOffset as u64;
            if start > at {
                visit(at, start.min(end))?;
            }
            at = at.max(start + r.Length as u64).min(end);
        }
        if ok != 0 {
            if at < end {
                visit(at, end)?;
            }
            break;
        }
        if at == before {
            return Err(io::ErrorKind::InvalidData.into());
        }
    }
    Ok(())
}

/// Reserve an exact byte range, allowing physical EOF to grow. FileAllocationInfo
/// alone can succeed without committing space on sparse files. Writes are
/// bounded by the requested holes, even at very large sparse offsets.
pub fn materialize_range(file: &File, offset: u64, end: u64) -> io::Result<()> {
    if offset >= end || end > i64::MAX as u64 {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    static ZERO: [u8; 65536] = [0; 65536];
    // Flush cached data before asking NTFS which byte ranges contain data.
    file.sync_data()?;
    holes(file, offset, end, |mut at, stop| {
        while at < stop {
            let n = (stop - at).min(ZERO.len() as u64) as usize;
            file.write_all_at(&ZERO[..n], at)?;
            at += n as u64;
        }
        Ok(())
    })?;
    file.sync_data()?;
    holes(file, offset, end, |_, _| {
        Err(io::ErrorKind::Unsupported.into())
    })
}
