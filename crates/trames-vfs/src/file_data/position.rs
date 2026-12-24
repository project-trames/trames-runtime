// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared open-file position. Only move the cursor and exchange wake
//! handles under the resident slot. Byte I/O, copyout and callbacks run outside.
use crate::{
    operation::{Gate, Permit},
    Errno, Result,
};
use alloc::{boxed::Box, sync::Arc};
use core::sync::atomic::{AtomicU64, Ordering};
use trames_kernel_files::PositionState;
pub(crate) use trames_kernel_files::Seek;
use trames_shared::{state::Slot, IoSignal, IoSubscription, Published, Readiness};

#[derive(Default)]
pub(crate) struct FilePosition {
    state: Slot<Cursor>,
    committed: AtomicU64,
    pending_ready: Published<Arc<Readiness>>,
}
#[derive(Default)]
struct Cursor {
    position: PositionState,
    directory_after: Option<Box<[u8]>>,
    active: bool,
    // Allocated only when a synchronous owner actually obstructs a caller.
    wait: Option<Permit>,
    // An accepted transfer can finish during a synchronous transaction.
    // Its destructor cannot park. Publish the last such end at handoff.
    transfer: Option<u64>,
}
pub(crate) struct PositionGuard<'a> {
    owner: &'a FilePosition,
    state: PositionState,
    pub(crate) directory_after: Option<Box<[u8]>>,
}
impl PositionGuard<'_> {
    pub fn seek(&mut self, kind: Seek, length: u64, offset: i64, whence: u32) -> Result<u64> {
        use trames_kernel_files::SeekError::*;
        let before = self.state.value;
        let after = self
            .state
            .seek(kind, length, offset, whence)
            .map_err(|error| {
                Errno(match error {
                    Busy => 11,
                    Invalid => 22,
                    NoExtent => 6,
                })
            })?;
        if before != after {
            self.directory_after = None;
        }
        Ok(after)
    }
}
/// A synchronous write has changed data, but has not yet returned success.
/// Keep dup/read/seek on the existing position readiness while sync runs with
/// no position or inode lock held. Failure drops the candidate end unchanged.
pub(crate) struct WritePosition {
    position: Arc<FilePosition>,
    end: u64,
    commit: bool,
}
impl WritePosition {
    pub fn complete(mut self) {
        self.commit = true;
    }
}
impl Drop for WritePosition {
    fn drop(&mut self) {
        self.position.finish(self.commit.then_some(self.end));
    }
}
impl core::ops::Deref for PositionGuard<'_> {
    type Target = PositionState;
    fn deref(&self) -> &Self::Target {
        &self.state
    }
}
impl core::ops::DerefMut for PositionGuard<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.state
    }
}

impl Drop for PositionGuard<'_> {
    fn drop(&mut self) {
        let (wait, ready) = self.owner.state.with(|cursor| {
            debug_assert!(cursor.active);
            let mut position = core::mem::take(&mut self.state);
            if let Some(end) = cursor.transfer.take() {
                position.value = end;
            }
            self.owner
                .committed
                .store(position.value, Ordering::Relaxed);
            cursor.position = position;
            cursor.directory_after = self.directory_after.take();
            cursor.active = false;
            (cursor.wait.take(), !cursor.position.pending())
        });
        drop(wait);
        if ready {
            self.owner.wake();
        }
    }
}

impl FilePosition {
    pub fn begin_write(&self, offset: Option<u64>) -> Result<(u64, Option<PositionGuard<'_>>)> {
        if let Some(at) = offset {
            return Ok((at, None));
        }
        let state = self.acquire()?;
        Ok((state.value, Some(state)))
    }

    pub fn written(
        self: &Arc<Self>,
        mut state: PositionGuard<'_>,
        end: u64,
        sync: bool,
    ) -> Option<WritePosition> {
        debug_assert!(core::ptr::eq(self.as_ref(), state.owner));
        if !sync {
            state.value = end;
            return None;
        }
        state
            .reserve()
            .expect("write checked the position under this guard");
        drop(state);
        Some(WritePosition {
            position: self.clone(),
            end,
            commit: false,
        })
    }
    pub fn subscribe_pending(&self, signal: &Arc<IoSignal>) -> IoSubscription {
        self.pending_ready
            .get_or_publish(Default::default)
            .subscribe(signal)
    }

    fn wake(&self) {
        if let Some(ready) = self.pending_ready.get() {
            ready.notify_locked();
        }
    }
    pub fn finish(&self, end: Option<u64>) {
        self.state.with(|cursor| {
            debug_assert!(!cursor.active);
            cursor.position.finish(end);
            self.committed
                .store(cursor.position.value, Ordering::Relaxed);
        });
        self.wake();
    }
    /// Proc rendering and record locks can inspect their own active OFD.
    pub fn snapshot(&self) -> u64 {
        self.committed.load(Ordering::Relaxed)
    }
    pub fn busy(&self) -> bool {
        self.state
            .with(|cursor| cursor.active || cursor.position.pending())
    }
    /// Independent transfer and FUSE receipts have already accepted bytes.
    /// A concurrent pending reservation still owns its later commit/cancel.
    pub fn publish(&self, end: u64) {
        self.state.with(|cursor| {
            if cursor.active {
                cursor.transfer = Some(end);
            } else {
                cursor.position.value = end;
                self.committed.store(end, Ordering::Relaxed);
            }
        });
    }

    fn take<'a>(&'a self, cursor: &mut Cursor) -> Result<PositionGuard<'a>> {
        debug_assert!(!cursor.active);
        if cursor.position.pending() {
            return Err(Errno(11));
        }
        cursor.active = true;
        Ok(PositionGuard {
            owner: self,
            state: core::mem::take(&mut cursor.position),
            directory_after: cursor.directory_after.take(),
        })
    }
    pub fn try_acquire(&self) -> Option<PositionGuard<'_>> {
        self.state.with(|cursor| {
            if cursor.active {
                None
            } else {
                self.take(cursor).ok()
            }
        })
    }
    pub fn acquire(&self) -> Result<PositionGuard<'_>> {
        // Active owners never park. Pending receipts use subscribe_pending
        // and the original file-work retry protocol, even on Hosted.
        let mut prepared = None;
        loop {
            let wait = self.state.with(|cursor| {
                if !cursor.active {
                    return Ok(self.take(cursor));
                }
                if cursor.wait.is_none() {
                    cursor.wait = prepared.take();
                }
                Err(cursor.wait.as_ref().map(Permit::gate))
            });
            match wait {
                Ok(result) => return result,
                Err(None) => prepared = Arc::new(Gate::default()).try_enter(),
                #[cfg(not(target_os = "none"))]
                Err(Some(gate)) => drop(gate.enter_blocking()),
                #[cfg(target_os = "none")]
                Err(Some(gate)) => return Err(gate.pending()),
            }
        }
    }
}
