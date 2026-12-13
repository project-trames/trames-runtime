// SPDX-License-Identifier: GPL-3.0-or-later
//! LP64 process_vm and ptrace word transfers. Both direct memory and remote
//! transports advance the same pair of cursors. Only accepted bytes count.
use crate::{
    files::Errno,
    user_access::{Failure, PAGE_SIZE},
    GuestAbi,
};
use alloc::vec::Vec;
mod call;
pub use call::{Call, Scratch};
mod local;
mod remote;
pub use local::Local;
pub use remote::{Payload as RemotePayload, Remote, Target};
use trames_execution::GuestAbi as _;

/// Requests routed to the address-space owner, before ordinary ptrace dispatch.
pub fn trace_word(number: u32, request: u64) -> bool {
    number == 117 && matches!(request, 1 | 2 | 4 | 5)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Span {
    pub local: u64,
    pub remote: u64,
    pub len: usize,
}

/// Owned caller-side bytes for a single remote request. No memory view or
/// task lock is retained across page waits. A successful fragment is final.
pub struct Buffer {
    part: Span,
    bytes: Vec<u8>,
    copied: usize,
}

impl Buffer {
    pub fn new(part: Span, bytes: Vec<u8>) -> Self {
        assert!(bytes.len() <= part.len);
        Self {
            part,
            bytes,
            copied: 0,
        }
    }

    pub fn part(&self) -> Span {
        self.part
    }

    /// Only a permanent fault terminates the accepted prefix. A pending
    /// page suspends before the failing fragment with its original bytes.
    pub fn progress<F>(
        &mut self,
        mut copy: impl FnMut(u64, &mut [u8]) -> Result<(), crate::user_access::Failure<F>>,
    ) -> Result<usize, F> {
        use crate::user_access::Failure;
        while self.copied < self.bytes.len() {
            let Some(at) = self.part.local.checked_add(self.copied as u64) else {
                break;
            };
            let end = self
                .bytes
                .len()
                .min(self.copied + (PAGE_SIZE - at % PAGE_SIZE) as usize);
            match copy(at, &mut self.bytes[self.copied..end]) {
                Ok(()) => self.copied = end,
                Err(Failure::Page(fault)) => return Err(fault),
                Err(Failure::Error(_)) => break,
            }
        }
        Ok(self.copied)
    }

    pub fn into_prefix(mut self) -> Vec<u8> {
        self.bytes.truncate(self.copied);
        self.bytes
    }
}

struct Cursor {
    vectors: alloc::vec::IntoIter<(u64, u64)>,
    offset: u64,
}
impl Cursor {
    fn span(&mut self) -> Result<Option<(u64, u64)>, Errno> {
        while let Some(&(base, len)) = self.vectors.as_slice().first() {
            if self.offset < len {
                return Ok(Some((
                    base.checked_add(self.offset).ok_or(Errno(14))?,
                    len - self.offset,
                )));
            }
            self.vectors.next();
            self.offset = 0;
        }
        Ok(None)
    }
}

enum Payload {
    // For POKE, the local argument is the value itself, never a user pointer.
    Word { argument: u64, address: u64 },
    Vectors { local: Cursor, remote: Cursor },
}

pub struct Transfer {
    payload: Payload,
    write: bool,
    done: u64,
}

/// Sequential import keeps the original vector prefix and at most one
/// partially read descriptor. No borrowed memory crosses a page wait.
pub struct Import {
    number: u32,
    args: [u64; 6],
    local: Option<Cursor>,
    vectors: Vec<(u64, u64)>,
    bytes: [u8; 16],
    cursor: crate::user_access::Cursor,
}
impl Import {
    pub fn new(number: u32, args: [u64; 6]) -> Self {
        Self {
            number,
            args,
            local: None,
            vectors: Vec::new(),
            bytes: [0; 16],
            cursor: Default::default(),
        }
    }

    fn vectors<F>(
        &mut self,
        base: u64,
        count: u64,
        read: &mut impl FnMut(u64, &mut [u8]) -> Result<(), Failure<F>>,
    ) -> Result<Cursor, Failure<F>> {
        if count > 1024 {
            return Err(Failure::Error(22));
        }
        if self.vectors.capacity() == 0 {
            self.vectors.reserve_exact(count as usize);
        }
        while self.vectors.len() < count as usize {
            let at = base
                .checked_add(self.vectors.len() as u64 * 16)
                .ok_or(Failure::Error(14))?;
            self.cursor.load_with(at, &mut self.bytes, &mut *read)?;
            let address = u64::from_le_bytes(self.bytes[..8].try_into().unwrap());
            let len = i64::from_le_bytes(self.bytes[8..].try_into().unwrap());
            self.vectors
                .push((address, u64::try_from(len).map_err(|_| Failure::Error(22))?));
        }
        Ok(Cursor {
            vectors: core::mem::take(&mut self.vectors).into_iter(),
            offset: 0,
        })
    }

    /// Retry only after a page dependency. Neither an empty transfer nor
    /// a vector import error authorizes resolving a target task.
    pub fn progress<F>(
        &mut self,
        mut read: impl FnMut(u64, &mut [u8]) -> Result<(), Failure<F>>,
    ) -> Result<Option<Transfer>, Failure<F>> {
        let args = self.args;
        if trace_word(self.number, args[0]) {
            return Ok(Some(Transfer {
                payload: Payload::Word {
                    argument: args[3],
                    address: args[2],
                },
                write: matches!(args[0], 4 | 5),
                done: 0,
            }));
        }
        if !matches!(self.number, 270 | 271) || args[5] != 0 {
            return Err(Failure::Error(22));
        }
        if self.local.is_none() {
            let mut local = self.vectors(args[1], args[2], &mut read)?;
            let max = i32::MAX as u64 & !(PAGE_SIZE - 1);
            let mut remaining = max;
            for (base, length) in local.vectors.as_mut_slice() {
                // A single ubuf is capped first. For an iovec array Linux
                // checks each original local range before limiting the sum.
                let checked = if args[2] == 1 {
                    (*length).min(remaining)
                } else {
                    *length
                };
                let address = *base & GuestAbi::FAULT_ADDRESS_MASK;
                if address
                    .checked_add(checked)
                    .is_none_or(|end| end > GuestAbi::ADDRESS_LIMIT)
                {
                    return Err(Failure::Error(14));
                }
                *length = (*length).min(remaining);
                remaining -= *length;
            }
            if remaining == max {
                return Ok(None);
            }
            self.local = Some(local);
        }
        let remote = self.vectors(args[3], args[4], &mut read)?;
        if remote.vectors.as_slice().iter().all(|v| v.1 == 0) {
            return Ok(None);
        }
        Ok(Some(Transfer {
            payload: Payload::Vectors {
                local: self.local.take().unwrap(),
                remote,
            },
            write: self.number == 271,
            done: 0,
        }))
    }
}

impl Transfer {
    pub fn import(
        number: u32,
        args: [u64; 6],
        mut read: impl FnMut(u64, &mut [u8]) -> Result<(), Errno>,
    ) -> Result<Option<Self>, Errno> {
        Import::new(number, args)
            .progress::<core::convert::Infallible>(|at, part| {
                read(at, part).map_err(|e| Failure::Error(e.0))
            })
            .map_err(|e| match e {
                Failure::Error(n) => Errno(n),
                Failure::Page(never) => match never {},
            })
    }

    pub fn write(&self) -> bool {
        self.write
    }
    pub fn word(&self) -> bool {
        matches!(self.payload, Payload::Word { .. })
    }

    /// Repeated inspection before a completion always yields the same span.
    /// Local copies stop at both page boundaries. Remote transports may
    /// batch pages up to their own bounded window.
    pub fn span(&mut self, window: usize, split_pages: bool) -> Result<Option<Span>, Errno> {
        match &mut self.payload {
            Payload::Word { argument, address } => Ok(Some(Span {
                local: *argument,
                remote: *address,
                len: 8,
            })),
            Payload::Vectors { local, remote } => {
                let Some((local, n)) = local.span()? else {
                    return Ok(None);
                };
                let Some((remote, m)) = remote.span()? else {
                    return Ok(None);
                };
                let mut len = n.min(m).min(window as u64);
                if split_pages {
                    len = len
                        .min(PAGE_SIZE - local % PAGE_SIZE)
                        .min(PAGE_SIZE - remote % PAGE_SIZE);
                }
                Ok(Some(Span {
                    local,
                    remote,
                    len: len as usize,
                }))
            }
        }
    }

    /// Word requests return zero only after a complete word. Vector copies
    /// return a successful prefix even if a later page or target disappears.
    pub fn accept(&mut self, part: Span, count: usize) -> Result<Option<u64>, Errno> {
        let Payload::Vectors { local, remote } = &mut self.payload else {
            return if count == 8 {
                Ok(Some(0))
            } else {
                Err(Errno(5))
            };
        };
        if count > part.len || count == 0 {
            return self.failure(Errno(14)).map(Some);
        }
        self.done += count as u64;
        local.offset += count as u64;
        remote.offset += count as u64;
        Ok((count < part.len).then_some(self.done))
    }

    pub fn copied(&self) -> u64 {
        self.done
    }
    pub fn failure(&self, error: Errno) -> Result<u64, Errno> {
        if self.done != 0 {
            Ok(self.done)
        } else {
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_dependent_buffers_only_retry_the_unaccepted_fragment() {
        use crate::user_access::Failure;
        let mut buffer = Buffer::new(
            Span {
                local: 0xffe,
                remote: 0,
                len: 6,
            },
            alloc::vec![0;6],
        );
        assert_eq!(
            buffer.progress(|at, b| {
                if at == 0x1000 {
                    return Err(Failure::Page(9));
                }
                b.fill(3);
                Ok(())
            }),
            Err(9)
        );
        assert_eq!(
            buffer.progress::<()>(|at, b| {
                assert_eq!(at, 0x1000);
                b.fill(4);
                Ok(())
            }),
            Ok(6)
        );
        assert_eq!(buffer.into_prefix(), [3, 3, 4, 4, 4, 4]);
    }

    #[test]
    fn split_pages_and_remote_windows_share_partial_progress() {
        let mut t = Transfer::import(270, [0, 0, 2, 32, 1, 0], |at, pair| {
            let (base, len) = match at {
                0 => (0u64, 0u64),
                16 => (0x1ffe, 12),
                32 => (0x3ffc, 12),
                _ => unreachable!(),
            };
            pair[..8].copy_from_slice(&base.to_le_bytes());
            pair[8..].copy_from_slice(&len.to_le_bytes());
            Ok(())
        })
        .unwrap()
        .unwrap();
        let first = t.span(64, true).unwrap().unwrap();
        assert_eq!(
            first,
            Span {
                local: 0x1ffe,
                remote: 0x3ffc,
                len: 2
            }
        );
        assert_eq!(t.span(64, true).unwrap(), Some(first));
        assert_eq!(t.accept(first, 2), Ok(None));
        assert_eq!(t.span(64, true).unwrap().unwrap().len, 2);
        let second = t.span(7, false).unwrap().unwrap();
        assert_eq!(
            second,
            Span {
                local: 0x2000,
                remote: 0x3ffe,
                len: 7
            }
        );
        assert_eq!(t.accept(second, 4), Ok(Some(6)));
        assert_eq!(t.failure(Errno(3)), Ok(6));
    }

    #[test]
    fn trace_words_skip_vector_import_and_require_eight_bytes() {
        for request in [1, 2, 4, 5] {
            let mut t = Transfer::import(
                117,
                [request, 42, 0x1000, u64::MAX, 0, 0],
                |_, _| unreachable!(),
            )
            .unwrap()
            .unwrap();
            assert!(t.word());
            assert_eq!(t.write(), request >= 4);
            let word = t.span(4096, true).unwrap().unwrap();
            assert_eq!(
                word,
                Span {
                    local: u64::MAX,
                    remote: 0x1000,
                    len: 8
                }
            );
            assert_eq!(t.accept(word, 4), Err(Errno(5)));
            assert_eq!(t.accept(word, 8), Ok(Some(0)));
        }
        assert!(!trace_word(117, 3));
        assert!(!trace_word(270, 1));
    }
}
