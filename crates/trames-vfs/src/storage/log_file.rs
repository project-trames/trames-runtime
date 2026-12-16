// SPDX-License-Identifier: GPL-3.0-or-later
//! The checkpoint lease serializes this handle, its cursor and the logical
//! image. A failed rollback must stop publication and reclamation until reopen.
use super::provider::RecordIo;
use crate::{resource_io::host_errno, Errno, Result};
use alloc::boxed::Box;
use trames_shared::io::{Seek, SeekFrom};

pub(super) struct LogFile {
    file: Box<dyn RecordIo>,
    end: u64,
    dirty: bool,
    failed: bool,
}

impl LogFile {
    pub(super) fn open(mut file: Box<dyn RecordIo>) -> Result<Self> {
        let end = file.seek(SeekFrom::End(0)).map_err(host_errno)?;
        Ok(Self {
            file,
            end,
            dirty: false,
            failed: false,
        })
    }
    pub(super) fn failed(&self) -> bool {
        self.failed
    }
    fn usable(&self) -> Result<()> {
        if self.failed {
            Err(Errno(5))
        } else {
            Ok(())
        }
    }
    pub(super) fn flush(&mut self) -> Result<bool> {
        self.usable()?;
        if !self.dirty {
            return Ok(false);
        }
        self.file.sync_all().map_err(host_errno)?;
        self.dirty = false;
        Ok(true)
    }
    fn truncate(&mut self, end: u64) -> Result<()> {
        self.file.set_len(end).map_err(host_errno)?;
        if self.file.seek(SeekFrom::Start(end)).map_err(host_errno)? != end {
            return Err(Errno(5));
        }
        self.end = end;
        self.dirty = true;
        Ok(())
    }
    pub(super) fn clear(&mut self) -> Result<()> {
        self.usable()?;
        if let Err(error) = self.truncate(0) {
            // A successful truncate followed by a failed seek leaves the
            // next write position unknown, even after the manifest rename.
            self.failed = true;
            return Err(error);
        }
        self.flush().map(|_| ())
    }
    pub(super) fn append(
        &mut self,
        len: usize,
        write: impl FnOnce(&mut dyn RecordIo) -> Result<()>,
        #[cfg(test)] rollback_failures: &core::sync::atomic::AtomicUsize,
    ) -> Result<u64> {
        self.usable()?;
        let end = self.end.checked_add(len as u64).ok_or(Errno(75))?;
        if let Err(error) = write(self.file.as_mut()) {
            #[cfg(test)]
            let forced = {
                use core::sync::atomic::Ordering::Relaxed;
                rollback_failures
                    .try_update(Relaxed, Relaxed, |n| n.checked_sub(1))
                    .is_ok()
            };
            #[cfg(not(test))]
            let forced = false;
            if forced || self.truncate(self.end).is_err() {
                self.failed = true;
            }
            return Err(error);
        }
        self.end = end;
        self.dirty = true;
        Ok(end)
    }
}
