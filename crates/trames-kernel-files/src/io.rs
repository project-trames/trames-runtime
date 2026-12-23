// SPDX-License-Identifier: GPL-3.0-or-later
//! File I/O policy after ABI decoding. No user pointers, host resources or
//! synchronization guards survive in the resumable state.
use crate::status::{fd_can_read, fd_can_write, O_APPEND};

const MAX_OFFSET: u64 = i64::MAX as u64;

/// Descriptor operations with no user payload. The offset and length
/// widths differ between the syscall and SQE layouts. Normalize once.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FileControl {
    Sync {
        data_only: bool,
    },
    SyncRange {
        offset: u64,
        length: u64,
        flags: u32,
    },
    Allocate {
        mode: u32,
        offset: u64,
        length: u64,
    },
    Truncate(u64),
}
impl FileControl {
    pub fn syscall(number: u32, a: [u64; 6]) -> Option<Self> {
        Some(match number {
            46 => Self::Truncate(a[1]),
            47 => Self::Allocate {
                mode: a[1] as u32,
                offset: a[2],
                length: a[3],
            },
            82 | 83 => Self::Sync {
                data_only: number == 83,
            },
            84 => Self::SyncRange {
                offset: a[1],
                length: a[2],
                flags: a[3] as u32,
            },
            _ => return None,
        })
    }
}

pub fn sync_range(offset: u64, length: u64, flags: u32) -> Result<(), crate::Errno> {
    if flags & !7 != 0 || offset > MAX_OFFSET || length > MAX_OFFSET - offset {
        return Err(crate::Errno(22));
    }
    Ok(())
}

#[derive(Debug, Eq, PartialEq)]
pub enum Error {
    BadAccess,
    Invalid,
    Overflow,
    FileTooLarge,
    /// The caller must also deliver SIGXFSZ to the task issuing this request.
    SizeLimit,
}

#[derive(Clone, Copy)]
pub enum Transfer {
    CopyRange,
    SendfileOrSplice,
    Tee,
}

impl Transfer {
    pub fn check(self, input: u32, output: u32) -> Result<(), Error> {
        if !fd_can_read(input) || !fd_can_write(output) {
            return Err(Error::BadAccess);
        }
        if output & O_APPEND == 0 {
            return Ok(());
        }
        match self {
            Self::CopyRange => Err(Error::BadAccess),
            Self::SendfileOrSplice => Err(Error::Invalid),
            Self::Tee => Ok(()),
        }
    }
}

/// Register layout after the architecture adapter has translated the
/// syscall number. Pointers and size_t are LP64, fds and flags are not.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CopyArgs {
    pub input: u32,
    pub output: u32,
    pub from: u64,
    pub to: u64,
    pub count: u64,
    pub flags: u32,
}

impl CopyArgs {
    pub fn decode(number: u32, args: [u64; 6]) -> Self {
        let [input, from, output, to, count, flags] = match number {
            76 | 285 => args,
            71 => [args[1], args[2], args[0], 0, args[3], 0],
            _ => unreachable!("only splice, copy_file_range and sendfile"),
        };
        Self {
            input: input as u32,
            output: output as u32,
            from,
            to,
            count,
            flags: flags as u32,
        }
    }
}

/// Ordinary reads and writes validate the original range before EOF, transport
/// chunking or O_APPEND can change the effective offset or count.
pub fn check_range(offset: u64, count: u64) -> Result<(), Error> {
    if offset > MAX_OFFSET || count > MAX_OFFSET - offset {
        Err(Error::Invalid)
    } else {
        Ok(())
    }
}

/// Apply RLIMIT_FSIZE at the actual destination. Empty ordinary writes skip
/// this step. copy_file_range checks the destination even at source EOF.
pub fn write_length(start: u64, count: u64, size_limit: u64) -> Result<u64, Error> {
    if start >= size_limit {
        return Err(Error::SizeLimit);
    }
    if start >= MAX_OFFSET {
        return Err(Error::FileTooLarge);
    }
    Ok(count.min(size_limit.min(MAX_OFFSET) - start))
}

/// File identity comes from the original inode and device. Check both
/// unsigned additions before truncation. Test overlap on the effective span.
pub fn copy_length(
    from: u64,
    to: u64,
    count: u64,
    source_len: u64,
    size_limit: u64,
    same_file: bool,
) -> Result<u64, Error> {
    from.checked_add(count).ok_or(Error::Overflow)?;
    to.checked_add(count).ok_or(Error::Overflow)?;
    if from > MAX_OFFSET || to > MAX_OFFSET {
        return Err(Error::Invalid);
    }
    let count = write_length(to, count, size_limit)?.min(source_len.saturating_sub(from));
    if same_file && from.abs_diff(to) < count {
        return Err(Error::Invalid);
    }
    Ok(count)
}

/// One accepted byte buffer. Keep the range originally validated, the
/// effective next write offset and the prefix accepted by the provider
/// distinct. A native append may start later than the cached EOF.
pub struct WriteProgress {
    requested_offset: u64,
    count: usize,
    size_limit: u64,
    next: u64,
    done: usize,
    append: bool,
    phase: Phase,
}

#[derive(PartialEq)]
enum Phase {
    Data,
    Sync,
    Complete,
}

impl WriteProgress {
    pub fn new(
        requested_offset: u64,
        count: usize,
        size_limit: u64,
        append_eof: Option<u64>,
    ) -> Self {
        Self {
            requested_offset,
            count,
            size_limit,
            next: append_eof.unwrap_or(requested_offset),
            done: 0,
            append: append_eof.is_some(),
            phase: Phase::Data,
        }
    }
    pub fn original_range(&self) -> (u64, usize) {
        (self.requested_offset, self.count)
    }
    pub fn size_limit(&self) -> u64 {
        self.size_limit
    }
    pub fn remaining(&self) -> core::ops::Range<usize> {
        self.done..self.count
    }
    pub fn offset(&self) -> u64 {
        self.next
    }
    pub fn append(&self) -> bool {
        self.append && self.done == 0
    }
    pub fn writing(&self) -> bool {
        self.phase == Phase::Data
    }
    pub fn done(&self) -> usize {
        self.done
    }
    /// The provider reports either a byte count or both count and actual end.
    pub fn record(&mut self, count: usize, end: Option<u64>) {
        assert!(self.writing() && count <= self.count - self.done);
        if count != 0 {
            self.done += count;
            self.next = end.unwrap_or_else(|| self.next + count as u64);
            assert!(
                self.next >= self.done as u64,
                "backend end precedes its committed prefix"
            );
        }
    }
    pub fn finish_data(&mut self, sync: bool) {
        self.phase = if sync { Phase::Sync } else { Phase::Complete };
    }
    pub fn synced(&mut self) {
        debug_assert!(self.phase == Phase::Sync);
        self.phase = Phase::Complete;
    }
    /// Interrupted data copies report their prefix. A failed durability step
    /// leaves the OFD offset unchanged even though the data was already written.
    pub fn visible_prefix(&self) -> usize {
        if self.phase == Phase::Sync {
            0
        } else {
            self.done
        }
    }
    pub fn committed_end(&self) -> Option<u64> {
        (self.visible_prefix() != 0).then_some(self.next)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn copy_layout_preserves_offsets_and_narrows_unsigned_ints() {
        let high = 1 << 32;
        let args = [high + 1, high + 2, high + 3, high + 4, high + 5, high];
        let range = CopyArgs::decode(285, args);
        assert_eq!(
            range,
            CopyArgs {
                input: 1,
                output: 3,
                from: high + 2,
                to: high + 4,
                count: high + 5,
                flags: 0
            }
        );
        let send = CopyArgs::decode(71, args);
        assert_eq!(
            send,
            CopyArgs {
                input: 2,
                output: 1,
                from: high + 3,
                to: 0,
                count: high + 4,
                flags: 0
            }
        );
    }
    #[test]
    fn modes_distinguish_copy_from_streams() {
        assert_eq!(
            Transfer::CopyRange.check(0, 1 | O_APPEND),
            Err(Error::BadAccess)
        );
        assert_eq!(
            Transfer::SendfileOrSplice.check(0, 1 | O_APPEND),
            Err(Error::Invalid)
        );
        assert_eq!(Transfer::Tee.check(0, 1 | O_APPEND), Ok(()));
        assert_eq!(Transfer::CopyRange.check(1, 1), Err(Error::BadAccess));
        assert_eq!(Transfer::CopyRange.check(0, 0), Err(Error::BadAccess));
    }
    #[test]
    fn requested_range_precedes_eof_and_placement() {
        assert_eq!(check_range(MAX_OFFSET - 1, 1), Ok(()));
        assert_eq!(check_range(MAX_OFFSET, 1), Err(Error::Invalid));
        assert_eq!(check_range(u64::MAX, 0), Err(Error::Invalid));
        assert_eq!(
            copy_length(u64::MAX, 3, 1, 0, 3, false),
            Err(Error::Overflow)
        );
        assert_eq!(
            copy_length(0, u64::MAX, 1, 0, 3, false),
            Err(Error::Overflow)
        );
        assert_eq!(copy_length(8, 3, 0, 8, 3, false), Err(Error::SizeLimit));
        assert_eq!(copy_length(8, 2, 2, 8, 3, false), Ok(0));
    }
    #[test]
    fn effective_range_controls_overlap_and_signals() {
        assert_eq!(copy_length(0, 4, 6, 8, 6, true), Ok(2));
        assert_eq!(copy_length(0, 4, 6, 8, 9, true), Err(Error::Invalid));
        assert_eq!(
            write_length(MAX_OFFSET, 1, u64::MAX),
            Err(Error::FileTooLarge)
        );
        assert_eq!(write_length(MAX_OFFSET - 1, 8, u64::MAX), Ok(1));
        assert_eq!(write_length(4, 8, 7), Ok(3));
        assert_eq!(write_length(7, 1, 7), Err(Error::SizeLimit));
    }
    #[test]
    fn suspended_append_pins_actual_end_and_sync_controls_visibility() {
        let mut write = WriteProgress::new(2, 6, 20, Some(4));
        write.record(0, None);
        assert!(write.append());
        assert_eq!(write.committed_end(), None);
        write.record(2, Some(12));
        assert_eq!(write.original_range(), (2, 6));
        assert_eq!(write.remaining(), 2..6);
        assert_eq!(write.committed_end(), Some(12));
        assert!(!write.append());
        write.record(1, None);
        write.finish_data(true);
        assert_eq!(write.visible_prefix(), 0);
        assert_eq!(write.committed_end(), None);
        write.synced();
        assert_eq!(write.visible_prefix(), 3);
        assert_eq!(write.committed_end(), Some(13));
    }
}
