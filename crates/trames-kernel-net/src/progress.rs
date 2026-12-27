// SPDX-License-Identifier: GPL-3.0-or-later
//! Progress retained across socket waits. User memory, saved packets and
//! transport references stay with the caller.
use crate::{NetError, Result};

pub const MSG_OOB: u32 = 1;
pub const MSG_PEEK: u32 = 2;
pub const MSG_TRUNC: u32 = 0x20;
pub const MSG_DONTWAIT: u32 = 0x40;
pub const MSG_WAITALL: u32 = 0x100;
pub const MSG_ERRQUEUE: u32 = 0x2000;
pub const MSG_NOSIGNAL: u32 = 0x4000;
pub const MSG_MORE: u32 = 0x8000;

pub struct MessageProgress {
    bytes: usize,
    flags: u32,
}

impl MessageProgress {
    pub fn new(flags: u32) -> Self {
        Self { bytes: 0, flags }
    }
    pub fn flags(&self) -> u32 {
        self.flags
    }
    pub fn offset(&self) -> usize {
        self.bytes
    }
    pub fn partial(&self) -> Option<u64> {
        (self.bytes != 0).then_some(self.bytes as u64)
    }

    /// EAGAIN leaves the operation available to the scheduler. Other errors
    /// after a partial transfer complete the call with the prior byte count.
    pub fn failed(&self, error: NetError) -> Result<u64> {
        if error.0 == 11 {
            Err(error)
        } else {
            self.partial().ok_or(error)
        }
    }

    /// Only query live endpoint state when another send could be necessary.
    /// A zero-byte send ends this attempt, including an empty datagram.
    pub fn sent(
        &mut self,
        n: usize,
        total: usize,
        retained: bool,
        blocking_stream: impl FnOnce() -> bool,
    ) -> Option<u64> {
        self.bytes += n;
        if self.bytes >= total
            || n == 0
            || !retained
            || self.flags & MSG_DONTWAIT != 0
            || !blocking_stream()
        {
            Some(self.bytes as u64)
        } else {
            None
        }
    }

    pub fn receive(&self, nonblocking: bool) -> ReceiveAttempt {
        ReceiveAttempt {
            flags: self.flags | if nonblocking { MSG_DONTWAIT } else { 0 },
            offset: if self.flags & MSG_PEEK != 0 {
                0
            } else {
                self.bytes
            },
        }
    }

    /// Advance only after all guest copies succeed. A fault and replay must
    /// not turn one receive into two. Error queue reads report copied bytes.
    pub fn received(
        &mut self,
        request: ReceiveAttempt,
        record: ReceiveRecord,
        capacity: usize,
        retained: bool,
    ) -> Result<u64> {
        let copied = if request.flags & MSG_TRUNC != 0 && !record.error {
            record.length
        } else {
            record.copied
        };
        self.bytes = request.offset + copied;
        let target = if request.flags & MSG_WAITALL != 0 {
            capacity
        } else {
            capacity.min(record.stream_minimum)
        };
        if retained
            && request.flags & MSG_DONTWAIT == 0
            && record.stream_minimum != 0
            && copied != 0
            && self.bytes < target
        {
            Err(NetError(11))
        } else {
            Ok(self.bytes as u64)
        }
    }
}

pub struct ReceiveAttempt {
    pub flags: u32,
    pub offset: usize,
}

pub struct ReceiveRecord {
    pub length: usize,
    pub copied: usize,
    pub stream_minimum: usize,
    pub error: bool,
    pub truncated: bool,
}
impl ReceiveRecord {
    pub fn output_flags(&self, request: &ReceiveAttempt, control_truncated: bool) -> u32 {
        (request.flags & MSG_OOB)
            | (if self.truncated { MSG_TRUNC } else { 0 })
            | (if self.error { MSG_ERRQUEUE } else { 0 })
            | (if control_truncated { 8 } else { 0 })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn stream(n: usize) -> ReceiveRecord {
        ReceiveRecord {
            length: n,
            copied: n,
            stream_minimum: 4,
            error: false,
            truncated: false,
        }
    }
    #[test]
    fn progress_survives_wait_and_only_blocking_streams_continue() {
        let mut progress = MessageProgress::new(0);
        assert_eq!(progress.failed(NetError(32)), Err(NetError(32)));
        assert_eq!(progress.sent(2, 5, true, || true), None);
        assert_eq!(progress.failed(NetError(11)), Err(NetError(11)));
        assert_eq!(progress.failed(NetError(32)), Ok(2));
        assert_eq!(progress.sent(3, 5, true, || panic!()), Some(5));
        for (flags, n, retained) in [(0, 0, true), (MSG_DONTWAIT, 2, true), (0, 1, false)] {
            let mut progress = MessageProgress::new(flags);
            assert_eq!(progress.sent(n, 5, retained, || panic!()), Some(n as u64));
        }
    }
    #[test]
    fn peek_replaces_prefix_and_waitall_respects_a_live_nonblock_change() {
        let mut progress = MessageProgress::new(MSG_PEEK | MSG_WAITALL);
        let first = progress.receive(false);
        assert_eq!(
            progress.received(first, stream(4), 6, true),
            Err(NetError(11))
        );
        assert_eq!(progress.partial(), Some(4));
        let next = progress.receive(true);
        assert_eq!(next.offset, 0);
        assert_eq!(progress.received(next, stream(5), 6, true), Ok(5));
        let mut progress = MessageProgress::new(0);
        assert_eq!(
            progress.received(progress.receive(false), stream(2), 10, true),
            Err(NetError(11))
        );
        let next = progress.receive(false);
        assert_eq!(next.offset, 2);
        assert_eq!(progress.received(next, stream(2), 10, true), Ok(4));
    }
    #[test]
    fn truncation_counts_record_length_except_on_the_error_queue() {
        for error in [false, true] {
            let mut progress = MessageProgress::new(MSG_TRUNC | MSG_OOB | MSG_WAITALL);
            let request = progress.receive(false);
            let record = ReceiveRecord {
                length: 64,
                copied: 4,
                stream_minimum: 0,
                error,
                truncated: true,
            };
            assert_eq!(
                record.output_flags(&request, true),
                MSG_OOB | MSG_TRUNC | 8 | if error { MSG_ERRQUEUE } else { 0 }
            );
            assert_eq!(
                progress.received(request, record, 4, true),
                Ok(if error { 4 } else { 64 })
            );
        }
    }
}
