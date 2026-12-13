// SPDX-License-Identifier: GPL-3.0-or-later
//! Complete input before resolving a PID. Publish at most once, then retain
//! the predecessor until copyout completes, faults permanently or is cancelled.
use super::Pair;
use crate::user_access::{Cursor, Failure, UserMemory};

pub struct Transfer {
    resource: u64,
    input: Option<u64>,
    output: Option<u64>,
    bytes: [u8; 16],
    cursor: Cursor,
    stage: Stage,
}
#[derive(Clone, Copy)]
enum Stage {
    Import,
    Export,
    Done(Result<(), u32>),
}

pub(super) fn encode(pair: Pair) -> [u8; 16] {
    let mut bytes = [0; 16];
    bytes[..8].copy_from_slice(&pair.0.to_le_bytes());
    bytes[8..].copy_from_slice(&pair.1.to_le_bytes());
    bytes
}

impl Transfer {
    pub fn new(number: u32, args: [u64; 6]) -> Self {
        Self {
            resource: (if number == 261 { args[1] } else { args[0] }) as u32 as u64,
            input: match number {
                164 => Some(args[1]),
                261 => (args[2] != 0).then_some(args[2]),
                _ => None,
            },
            output: match number {
                163 => Some(args[1]),
                261 => (args[3] != 0).then_some(args[3]),
                _ => None,
            },
            bytes: [0; 16],
            cursor: Cursor::default(),
            stage: Stage::Import,
        }
    }
    pub fn advance<M: UserMemory>(
        &mut self,
        memory: &mut M,
        exchange: impl FnOnce(u64, Option<Pair>) -> Result<Pair, u32>,
    ) -> Result<(), Failure<M::Fault>> {
        let result = self.progress(memory, exchange);
        match result {
            Ok(()) => self.stage = Stage::Done(Ok(())),
            Err(Failure::Error(n)) => self.stage = Stage::Done(Err(n)),
            Err(Failure::Page(_)) => {}
        }
        result
    }
    fn progress<M: UserMemory>(
        &mut self,
        memory: &mut M,
        exchange: impl FnOnce(u64, Option<Pair>) -> Result<Pair, u32>,
    ) -> Result<(), Failure<M::Fault>> {
        match self.stage {
            Stage::Done(result) => return result.map_err(Failure::Error),
            Stage::Import => {
                let next = if let Some(at) = self.input {
                    self.cursor.load(memory, at, &mut self.bytes)?;
                    Some((
                        u64::from_le_bytes(self.bytes[..8].try_into().unwrap()),
                        u64::from_le_bytes(self.bytes[8..].try_into().unwrap()),
                    ))
                } else {
                    None
                };
                let previous = exchange(self.resource, next).map_err(Failure::Error)?;
                self.bytes = encode(previous);
                self.stage = Stage::Export;
            }
            Stage::Export => {}
        }
        if let Some(at) = self.output {
            self.cursor.store(memory, at, &self.bytes)?;
        }
        Ok(())
    }
}
