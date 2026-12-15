// SPDX-License-Identifier: GPL-3.0-or-later
//! Original metadata snapshots. A page wait keeps the original values
//! and the output cursor. Only times() samples a clock on completion.
use crate::{
    usage::{self, Scope, Usage},
    user_access::{Cursor, Failure, UserMemory},
};
use core::time::Duration;
#[cfg(feature = "hosted")]
mod hosted;
#[cfg(feature = "hosted")]
pub use hosted::Call;

pub fn entry(number: u32) -> bool {
    matches!(number, 100 | 153 | 165)
}

enum Output {
    Robust {
        length: u64,
        pointer: u64,
        head: u64,
        stored_length: bool,
    },
    Times {
        address: u64,
        bytes: [u8; 32],
    },
    Usage {
        address: u64,
        value: Usage,
    },
    Done(Result<u64, u32>),
}

pub struct Snapshot {
    output: Output,
    cursor: Cursor,
}

impl Snapshot {
    /// Only invoke the selected provider. A null times buffer skips the
    /// process snapshot entirely. Invalid rusage scopes precede user access.
    pub fn new(
        number: u32,
        args: [u64; 6],
        head: impl FnOnce(u32) -> Result<u64, u32>,
        times: impl FnOnce() -> (Duration, Duration),
        usage: impl FnOnce(Scope) -> Usage,
    ) -> Result<Self, u32> {
        Self::accounted(
            number,
            args,
            head,
            || {
                let (own, children) = times();
                usage::times_bytes(own, children)
            },
            usage,
        )
    }

    pub fn accounted(
        number: u32,
        args: [u64; 6],
        head: impl FnOnce(u32) -> Result<u64, u32>,
        times: impl FnOnce() -> [u8; 32],
        usage: impl FnOnce(Scope) -> Usage,
    ) -> Result<Self, u32> {
        let output = match number {
            100 => return Ok(Self::robust(args[1], args[2], head(args[0] as u32)?)),
            153 => Output::Times {
                address: args[0],
                bytes: if args[0] != 0 { times() } else { [0; 32] },
            },
            165 => {
                let value = usage(Scope::parse(args[0] as i32)?);
                Output::Usage {
                    address: args[1],
                    value,
                }
            }
            _ => return Err(38),
        };
        Ok(Self {
            output,
            cursor: Cursor::default(),
        })
    }
    pub(crate) fn robust(pointer: u64, length: u64, head: u64) -> Self {
        Self {
            output: Output::Robust {
                pointer,
                length,
                head,
                stored_length: false,
            },
            cursor: Cursor::default(),
        }
    }
    pub fn cancel(&mut self) {
        if !matches!(self.output, Output::Done(_)) {
            self.output = Output::Done(Err(4));
        }
    }
    pub fn advance<M: UserMemory>(
        &mut self,
        memory: &mut M,
        elapsed: impl FnOnce() -> Duration,
    ) -> Result<u64, Failure<M::Fault>> {
        let result = self.progress(memory, elapsed);
        match &result {
            Ok(value) => self.output = Output::Done(Ok(*value)),
            Err(Failure::Error(n)) => self.output = Output::Done(Err(*n)),
            Err(Failure::Page(_)) => {}
        }
        result
    }
    fn progress<M: UserMemory>(
        &mut self,
        memory: &mut M,
        elapsed: impl FnOnce() -> Duration,
    ) -> Result<u64, Failure<M::Fault>> {
        match &mut self.output {
            Output::Robust {
                length,
                pointer,
                head,
                stored_length,
            } => {
                if !*stored_length {
                    memory.store(*length, &24u64.to_le_bytes())?;
                    *stored_length = true;
                }
                memory.store(*pointer, &head.to_le_bytes())?;
            }
            Output::Times { address, bytes } => {
                if *address != 0 {
                    self.cursor.store(memory, *address, bytes)?;
                }
                return Ok(usage::ticks(elapsed()));
            }
            Output::Usage { address, value } => {
                self.cursor.store(memory, *address, &value.encode())?
            }
            Output::Done(result) => return result.map_err(Failure::Error),
        }
        Ok(0)
    }
}
/// Both UTS setters take a Linux int, even on LP64. Negative values and
/// lengths exceeding the payload capacity fail before probing user pages.
pub fn uts_length(raw: u64) -> Option<usize> {
    let n = raw as u32;
    (n <= 64).then_some(n as usize)
}

/// Linux new_utsname. Namespace owners supply their current names,
/// and the caller supplies its architecture and release personality.
pub fn uts(machine: &[u8], hostname: &[u8], domainname: &[u8], uname26: bool) -> [u8; 390] {
    let mut fields = [0; 390];
    for (i, text) in [
        b"Linux".as_slice(),
        hostname,
        if uname26 {
            b"2.6.60-trames"
        } else {
            b"6.0.0-trames"
        },
        b"#1 Trames compatibility runtime",
        machine,
        domainname,
    ]
    .into_iter()
    .enumerate()
    {
        let text = &text[..text.len().min(64)];
        fields[i * 65..i * 65 + text.len()].copy_from_slice(text);
    }
    fields
}

#[cfg(test)]
mod tests;
