// SPDX-License-Identifier: GPL-3.0-or-later
//! One sequential writer per original WAL. Frames already admitted into the
//! in-memory image stay attached to its checkpoint, not to a syscall. Keep
//! complete frames until acknowledged and never regenerate a submitted prefix.
use super::*;
use crate::{cgroup::IoPermit, disk_provider::device::Submission, resource_io};
use alloc::{collections::VecDeque, sync::Arc, vec::Vec};
use trames_shared::{io::Write, ResourceWait};

struct Frame {
    bytes: Vec<u8>,
    confirmed: usize,
    permit: Option<IoPermit>,
}
impl Drop for Frame {
    fn drop(&mut self) {
        if self.confirmed != 0 {
            if let Some(permit) = self.permit.take() {
                permit.complete(self.confirmed as u64);
            }
        }
    }
}
#[derive(Default)]
pub(super) struct Ordered {
    frames: VecDeque<Frame>,
    write: Option<Arc<Submission>>,
    pub(super) barrier: Option<Arc<Submission>>,
    pub(super) reset: Option<Arc<Submission>>,
}
impl LogFile {
    pub(in crate::storage) fn queued(&self) -> bool {
        self.file.as_ref().unwrap().journal_queue().is_some()
            || self.pending.write.is_some()
            || self.pending.barrier.is_some()
            || self.pending.reset.is_some()
            || !self.pending.frames.is_empty()
    }
    pub(in crate::storage) fn enqueue(
        &mut self,
        scratch: &mut Vec<u8>,
        permit: Option<IoPermit>,
    ) -> Result<u64> {
        self.usable()?;
        let end = self
            .end
            .checked_add(scratch.len() as u64)
            .ok_or(Errno(75))?;
        // Account the frame only after every fallible admission. An earlier
        // failed transfer remains at the front for explicit sync/recovery.
        self.progress(false)?;
        self.pending.frames.try_reserve(1).map_err(|_| Errno(12))?;
        if self.pending.frames.is_empty() && self.pending.barrier.is_none() {
            if let Some(queue) = self.file.as_ref().unwrap().journal_queue() {
                self.pending.write = queue.append(scratch, false)?;
            }
        }
        self.pending.frames.push_back(Frame {
            bytes: core::mem::take(scratch),
            confirmed: 0,
            permit,
        });
        self.dirty = true;
        self.end = end;
        Ok(end)
    }
    pub(in crate::storage) fn drain(&mut self) -> Result<()> {
        self.usable()?;
        self.progress(true)
    }
    fn progress(&mut self, join: bool) -> Result<()> {
        if let Some(reset) = &self.pending.reset {
            reset.wait_ready()?;
            let status = self.pending.reset.take().unwrap().cleared();
            self.positioned(status, true)?;
        }
        if let Some(request) = &self.pending.barrier {
            if !join && (!request.ready() || request.failed() && !request.malformed()) {
                return Ok(());
            }
            request.wait_ready()?;
            let result = request.take().expect("journal owns its barrier");
            self.pending.barrier = None;
            result?;
            // New frames behind this barrier have not even been issued yet.
            self.dirty = !self.pending.frames.is_empty();
        }
        while let Some(head) = self.pending.frames.front_mut() {
            let count = if let Some(request) = &self.pending.write {
                if !join && (!request.ready() || request.failed() && !request.malformed()) {
                    return Ok(());
                }
                request.wait_ready()?;
                let result = request.take().expect("journal owns its sequential write");
                self.failed |= request.malformed();
                self.pending.write = None;
                result?.len()
            } else {
                let rest = &head.bytes[head.confirmed..];
                if let Some(queue) = self
                    .file
                    .as_ref()
                    .unwrap()
                    .journal_queue()
                    .filter(|_| resource_io::can_suspend() || !join)
                {
                    self.pending.write = queue.append(rest, join)?;
                    if self.pending.write.is_none() {
                        return Ok(());
                    }
                    continue;
                }
                // A final close can outlive the event source. Join the last
                // request first, then finish its unissued suffix on the same
                // handle through the synchronous startup/teardown transport.
                self.file
                    .as_mut()
                    .unwrap()
                    .write(rest)
                    .map_err(host_errno)?
            };
            if count == 0 {
                return Err(Errno(5));
            }
            head.confirmed += count;
            if head.confirmed == head.bytes.len() {
                self.pending.frames.pop_front();
            }
        }
        Ok(())
    }
}

impl Drop for LogFile {
    fn drop(&mut self) {
        // Final mount teardown normally drains the entire log. An error
        // before that drain must not let CLOSE overtake the last packet.
        let (operation, mut frame) = if let Some(write) = self.pending.write.take() {
            (write, self.pending.frames.pop_front())
        } else if let Some(barrier) = self
            .pending
            .barrier
            .take()
            .or_else(|| self.pending.reset.take())
        {
            (barrier, None)
        } else {
            return;
        };
        let handle = self.file.take();
        operation.abandon(Box::new(move |n, _| {
            if let Some(frame) = &mut frame {
                frame.confirmed += n;
            }
            drop(frame);
            drop(handle);
        }));
    }
}
