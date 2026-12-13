// SPDX-License-Identifier: GPL-3.0-or-later
//! One open file description. The enclosing object serializes transitions.
//! A parked operation owns the original OFD and its starting offset, never
//! the lock used to reserve it. Explicit offsets need no reservation.

#[derive(Default)]
pub struct PositionState {
    pub value: u64,
    pending: bool,
}

#[derive(Clone, Copy)]
pub enum Seek {
    /// Ordinary file, with generic SEEK_DATA/SEEK_HOLE semantics.
    File,
    /// Seekable device or virtual file without an extent map.
    Basic,
    /// /proc/*/mem uses an unsigned address and no SEEK_END.
    Memory,
}

#[derive(Debug, Eq, PartialEq)]
pub enum SeekError {
    Busy,
    Invalid,
    NoExtent,
}

impl PositionState {
    pub fn pending(&self) -> bool {
        self.pending
    }

    #[must_use]
    pub fn reserve(&mut self) -> Option<u64> {
        if self.pending {
            return None;
        }
        self.pending = true;
        Some(self.value)
    }

    /// Commit the accepted end (including short I/O) or cancel unchanged.
    /// Publish the snapshot before unlocking, then notify position waiters.
    pub fn finish(&mut self, end: Option<u64>) {
        assert!(self.pending);
        if let Some(end) = end {
            self.value = end;
        }
        self.pending = false;
    }

    pub fn seek(
        &mut self,
        kind: Seek,
        length: u64,
        offset: i64,
        whence: u32,
    ) -> Result<u64, SeekError> {
        use SeekError::*;
        if self.pending {
            return Err(Busy);
        }
        let next = match (kind, whence) {
            (Seek::Memory, 0) => offset as u64,
            (Seek::Memory, 1) => self.value.wrapping_add_signed(offset),
            (Seek::Memory, _) => return Err(Invalid),
            (Seek::File, 3 | 4) => {
                let start = u64::try_from(offset).map_err(|_| Invalid)?;
                if start >= length {
                    return Err(NoExtent);
                }
                if whence == 3 {
                    start
                } else {
                    length
                }
            }
            (_, 0..=2) => {
                let base = match whence {
                    0 => 0,
                    1 => self.value,
                    _ => length,
                };
                base.checked_add_signed(offset)
                    .filter(|&value| value <= i64::MAX as u64)
                    .ok_or(Invalid)?
            }
            _ => return Err(Invalid),
        };
        self.value = next;
        Ok(next)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn aliases_serialize_until_commit_or_cancel() {
        let mut p = PositionState::default();
        assert_eq!(p.reserve(), Some(0));
        assert_eq!(p.reserve(), None);
        assert_eq!(p.seek(Seek::File, 8, 5, 0), Err(SeekError::Busy));
        p.finish(Some(3));
        assert_eq!(p.reserve(), Some(3));
        p.finish(None);
        assert_eq!(p.seek(Seek::File, 8, -1, 1), Ok(2));
    }
    #[test]
    fn failed_seek_preserves_position_and_extent_rules() {
        let mut p = PositionState::default();
        assert_eq!(p.seek(Seek::File, 8, 3, 3), Ok(3));
        assert_eq!(p.seek(Seek::File, 8, 8, 4), Err(SeekError::NoExtent));
        assert_eq!(p.seek(Seek::File, 8, -1, 3), Err(SeekError::Invalid));
        assert_eq!(p.seek(Seek::Basic, 8, 1, 4), Err(SeekError::Invalid));
        assert_eq!(p.seek(Seek::File, 8, i64::MAX, 1), Err(SeekError::Invalid));
        assert_eq!(p.value, 3);
        assert_eq!(p.seek(Seek::File, 8, 2, 4), Ok(8));
        assert_eq!(p.seek(Seek::Basic, 8, -8, 2), Ok(0));
    }
    #[test]
    fn memory_seeks_wrap_only_for_addresses() {
        let mut p = PositionState::default();
        assert_eq!(p.seek(Seek::Memory, 0, -1, 0), Ok(u64::MAX));
        assert_eq!(p.seek(Seek::Memory, 0, 0, 2), Err(SeekError::Invalid));
        assert_eq!(p.seek(Seek::Memory, 0, 1, 1), Ok(0));
    }
}
