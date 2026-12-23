// SPDX-License-Identifier: GPL-3.0-or-later
//! The checkpoint lease serializes this handle, its cursor and the logical
//! image. A failed rollback must stop publication and reclamation until reopen.
use super::provider::{Position, RecordIo};
use crate::{resource_io::host_errno, Errno, Result};
use alloc::boxed::Box;
#[cfg(any(target_os = "none", test))]
mod pending;

pub(super) struct LogFile {
    // Taken only by final release if an accepted request still owns it.
    file: Option<Box<dyn RecordIo>>,
    end: u64,
    dirty: bool,
    failed: bool,
    #[cfg(any(target_os = "none", test))]
    pending: pending::Ordered,
}

impl LogFile {
    pub(super) fn new(file: Box<dyn RecordIo>) -> Self {
        Self {
            file: Some(file),
            end: 0,
            dirty: false,
            failed: false,
            #[cfg(any(target_os = "none", test))]
            pending: Default::default(),
        }
    }
    pub(super) fn positioned(&mut self, result: Position, durable: bool) -> Result<()> {
        match result {
            Position::Ready(end) => {
                self.end = end;
                self.dirty = !durable;
                Ok(())
            }
            Position::Unsynced(end, error) => {
                self.end = end;
                self.dirty = true;
                Err(error)
            }
            Position::Unknown(error) => {
                self.failed = true;
                Err(error)
            }
        }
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
        #[cfg(any(target_os = "none", test))]
        {
            self.drain()?;
            if !self.dirty {
                return Ok(true);
            }
            if crate::resource_io::can_suspend() {
                if let Some(queue) = self.file.as_ref().unwrap().journal_queue() {
                    self.pending.barrier = Some(queue.sync()?);
                    self.drain()?;
                    return Ok(true);
                }
            }
        }
        self.file.as_ref().unwrap().sync_all().map_err(host_errno)?;
        self.dirty = false;
        Ok(true)
    }
    fn truncate(&mut self, end: u64, sync: bool) -> Result<()> {
        let result = self.file.as_mut().unwrap().resize_at(end, sync);
        self.positioned(result, sync)
    }
    pub(super) fn clear(&mut self) -> Result<()> {
        self.usable()?;
        #[cfg(any(target_os = "none", test))]
        self.drain()?;
        if self.end == 0 {
            return self.flush().map(drop);
        }
        #[cfg(any(target_os = "none", test))]
        if crate::resource_io::can_suspend() {
            if let Some(queue) = self.file.as_ref().unwrap().journal_queue() {
                self.pending.reset = Some(queue.clear()?);
                return self.drain();
            }
        }
        self.truncate(0, true)
    }
    pub(super) fn append(
        &mut self,
        len: usize,
        write: impl FnOnce(&mut dyn RecordIo) -> Result<()>,
        #[cfg(test)] rollback_failures: &core::sync::atomic::AtomicUsize,
    ) -> Result<u64> {
        self.usable()?;
        let end = self.end.checked_add(len as u64).ok_or(Errno(75))?;
        if let Err(error) = write(self.file.as_deref_mut().unwrap()) {
            #[cfg(test)]
            let forced = {
                use core::sync::atomic::Ordering::Relaxed;
                rollback_failures
                    .try_update(Relaxed, Relaxed, |n| n.checked_sub(1))
                    .is_ok()
            };
            #[cfg(not(test))]
            let forced = false;
            if forced || self.truncate(self.end, false).is_err() {
                self.failed = true;
            }
            return Err(error);
        }
        self.end = end;
        self.dirty = true;
        Ok(end)
    }
}
