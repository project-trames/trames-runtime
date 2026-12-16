// SPDX-License-Identifier: GPL-3.0-or-later
//! Native object operations. Only this adapter needs the platform's
//! positioned I/O and allocation APIs for ordinary byte transactions.
use super::provider::ObjectIo;
use super::*;
use std::fs::File;
use trames_platform::fs::FileExt;

impl ObjectIo for File {
    fn read_at(&self, bytes: &mut [u8], offset: u64) -> io::Result<usize> {
        FileExt::read_at(self, bytes, offset)
    }
    fn write_at(&self, bytes: &[u8], offset: u64) -> io::Result<usize> {
        FileExt::write_at(self, bytes, offset)
    }
    fn set_len(&self, length: u64) -> io::Result<()> {
        File::set_len(self, length)
    }
    fn reserve(&self, offset: u64, end: u64) -> Result<()> {
        reserve_backing_range(self, offset, end)
    }
    fn sync_range(&self, offset: u64, length: u64, flags: u32) -> Result<()> {
        sync_backing_range(self, offset, length, flags)
    }
    fn sync(&self, data_only: bool) -> Result<()> {
        if data_only {
            self.sync_data()
        } else {
            self.sync_all()
        }
        .map_err(host_errno)
    }
    fn blocks(&self) -> Result<u64> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Ok(self.metadata().map_err(host_errno)?.blocks())
        }
        #[cfg(windows)]
        {
            Ok(trames_platform::file_allocated_bytes(self)
                .map_err(host_errno)?
                .div_ceil(512))
        }
    }
}

fn reserve_backing_range(file: &File, offset: u64, end: u64) -> Result<()> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let result = {
        use std::os::fd::AsRawFd;
        // SAFETY: A retained writable FD and a validated, nonnegative range.
        unsafe { libc::fallocate(file.as_raw_fd(), 1, offset as i64, (end - offset) as i64) }
    };
    #[cfg(target_vendor = "apple")]
    let result = {
        use std::os::{fd::AsRawFd, unix::fs::MetadataExt};
        let _ = offset;
        let allocated = file
            .metadata()
            .map_err(host_errno)?
            .blocks()
            .saturating_mul(512);
        if allocated >= end {
            return Ok(());
        }
        let mut request = libc::fstore_t {
            fst_flags: libc::F_ALLOCATEALL | libc::F_ALLOCATEPERSIST,
            fst_posmode: libc::F_PEOFPOSMODE,
            fst_offset: 0,
            fst_length: (end - allocated) as i64,
            fst_bytesalloc: 0,
        };
        // SAFETY: F_PREALLOCATE takes a mutable fstore_t on this retained FD.
        unsafe { libc::fcntl(file.as_raw_fd(), libc::F_PREALLOCATE, &mut request) }
    };
    #[cfg(windows)]
    {
        let _ = offset;
        trames_platform::reserve_file(file, end).map_err(|error| {
            if error.kind() == io::ErrorKind::Unsupported {
                Errno(95)
            } else {
                host_errno(error)
            }
        })?;
    }
    #[cfg(not(any(
        target_os = "linux",
        target_os = "android",
        target_vendor = "apple",
        windows
    )))]
    return Err(Errno(95));
    #[cfg(unix)]
    if result < 0 {
        return Err(host_errno(io::Error::last_os_error()));
    }
    Ok(())
}
// Apple filesystems expose a file-wide data flush. Keep the stronger wait
// confined to this explicit syscall; guest mapped-page writeback is ranged.
pub(crate) fn sync_backing_range(
    file: &std::fs::File,
    offset: u64,
    length: u64,
    flags: u32,
) -> Result<()> {
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        let result =
            unsafe { libc::sync_file_range(file.as_raw_fd(), offset as i64, length as i64, flags) };
        if result < 0 {
            return Err(host_errno(trames_shared::io::Error::last_os_error()));
        }
        Ok(())
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (offset, length, flags);
        file.sync_data().map_err(host_errno)
    }
}
