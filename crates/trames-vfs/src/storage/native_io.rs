// SPDX-License-Identifier: GPL-3.0-or-later
//! Native object operations. Only this adapter needs the platform's
//! positioned I/O and allocation APIs for ordinary byte transactions.
use super::*;
use crate::disk_io::ObjectIo;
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
