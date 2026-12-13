// SPDX-License-Identifier: GPL-3.0-or-later
//! A signal control retains the original input until one state transition,
//! then owns only the predecessor bytes. Each retry gets a fresh memory view.
use super::{Action, AltStack, MaskInput};
use crate::{
    rseq,
    sync::ShortLocks,
    user_access::{Cursor, Failure, UserMemory},
};

impl Action {
    pub(super) fn import_with<E>(
        a: [u64; 6],
        read: impl FnOnce(u64) -> Result<[u8; 32], E>,
        error: impl Fn(u32) -> E,
    ) -> Result<(usize, Option<Self>), E> {
        if a[3] != 8 {
            return Err(error(22));
        }
        let next = if a[1] == 0 {
            None
        } else {
            Some(Self::decode(read(a[1])?))
        };
        let signal = Self::validate(a[0] as u32, next.is_some()).map_err(error)?;
        Ok((signal, next))
    }
}
impl MaskInput {
    pub(super) fn import_with<E>(
        a: [u64; 6],
        read: impl FnOnce(u64) -> Result<[u8; 8], E>,
        error: impl Fn(u32) -> E,
    ) -> Result<Self, E> {
        if a[3] != 8 {
            return Err(error(22));
        }
        let bits = if a[1] == 0 {
            None
        } else {
            Some(u64::from_le_bytes(read(a[1])?))
        };
        Self::parse(a[0] as u32, bits).map_err(error)
    }
}

/// Only the original task and its original action table may supply these
/// transitions. No reference to the adapter is retained on suspension.
pub trait Controls {
    type Locks: ShortLocks;
    fn action(&self, signal: usize, next: Option<Action>) -> Action;
    /// Apply to the live mask and return the predecessor sampled at entry.
    fn mask(&self, input: MaskInput) -> u64;
    fn stack(&self, sp: u64, next: Option<AltStack>) -> Result<AltStack, u32>;
    fn pending(&self) -> u64;
    fn rseq(&self) -> &rseq::RseqFor<Self::Locks>;
}
enum Phase {
    Input {
        number: u32,
        args: [u64; 6],
        sp: u64,
        bytes: [u8; 32],
    },
    Output {
        address: u64,
        len: usize,
        bytes: [u8; 32],
    },
    Rseq(rseq::Call),
    Done(Result<(), u32>),
}
impl Phase {
    fn output(address: u64, data: &[u8]) -> Self {
        let mut bytes = [0; 32];
        bytes[..data.len()].copy_from_slice(data);
        Self::Output {
            address,
            bytes,
            len: data.len(),
        }
    }
    fn optional(address: u64, data: &[u8]) -> Self {
        if address == 0 {
            Self::Done(Ok(()))
        } else {
            Self::output(address, data)
        }
    }
}
pub struct ControlOperation {
    phase: Phase,
    cursor: Cursor,
}
impl ControlOperation {
    pub fn new(number: u32, args: [u64; 6], sp: u64) -> Self {
        Self {
            phase: Phase::Input {
                number,
                args,
                sp,
                bytes: [0; 32],
            },
            cursor: Cursor::default(),
        }
    }
    pub fn cancel(&mut self) {
        self.phase = Phase::Done(Err(4));
    }
    pub fn result(&self) -> Option<Result<(), u32>> {
        match self.phase {
            Phase::Done(result) => Some(result),
            _ => None,
        }
    }
    pub fn progress<M: UserMemory>(
        &mut self,
        memory: &mut M,
        task: &impl Controls,
    ) -> Result<(), Failure<M::Fault>> {
        let result = self.advance(memory, task);
        match result {
            Ok(()) => self.phase = Phase::Done(Ok(())),
            Err(Failure::Error(e)) => self.phase = Phase::Done(Err(e)),
            Err(Failure::Page(_)) => {}
        }
        result
    }
    fn advance<M: UserMemory>(
        &mut self,
        memory: &mut M,
        task: &impl Controls,
    ) -> Result<(), Failure<M::Fault>> {
        if let Phase::Input {
            number,
            args,
            sp,
            bytes,
        } = &mut self.phase
        {
            self.phase = match *number {
                132 => {
                    let next = if args[0] != 0 {
                        self.cursor.load(memory, args[0], &mut bytes[..24])?;
                        Some(AltStack::decode(bytes[..24].try_into().unwrap()))
                    } else {
                        None
                    };
                    let old = task.stack(*sp, next).map_err(Failure::Error)?;
                    Phase::optional(args[1], &old.encode(*sp))
                }
                134 => {
                    let (signal, next) = Action::import_with(
                        *args,
                        |at| {
                            self.cursor.load(memory, at, bytes)?;
                            Ok(*bytes)
                        },
                        Failure::Error,
                    )?;
                    let old = task.action(signal, next);
                    Phase::optional(args[2], &old.encode())
                }
                135 => {
                    let input = MaskInput::import_with(
                        *args,
                        |at| {
                            self.cursor.load(memory, at, &mut bytes[..8])?;
                            Ok(bytes[..8].try_into().unwrap())
                        },
                        Failure::Error,
                    )?;
                    Phase::optional(args[2], &task.mask(input).to_le_bytes())
                }
                136 if args[1] == 0 => Phase::Done(Ok(())),
                136 if args[1] <= 8 => {
                    Phase::output(args[0], &task.pending().to_le_bytes()[..args[1] as usize])
                }
                293 => Phase::Rseq(rseq::Call::new(*args)),
                _ => return Err(Failure::Error(22)),
            }
        }
        match &mut self.phase {
            Phase::Input { .. } => unreachable!(),
            Phase::Output {
                address,
                len,
                bytes,
            } => self.cursor.store(memory, *address, &bytes[..*len]),
            Phase::Rseq(call) => call.advance(task.rseq(), memory),
            Phase::Done(result) => result.map_err(Failure::Error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::cell::Cell;

    struct Task(Cell<u64>);
    impl Controls for Task {
        type Locks = crate::sync::Hosted;
        fn action(&self, _: usize, _: Option<Action>) -> Action {
            panic!()
        }
        fn stack(&self, _: u64, _: Option<AltStack>) -> Result<AltStack, u32> {
            panic!()
        }
        fn mask(&self, input: MaskInput) -> u64 {
            let next = input.apply(self.0.get()).unwrap();
            self.0.set(next);
            4
        }
        fn pending(&self) -> u64 {
            0x7788
        }
        fn rseq(&self) -> &rseq::RseqFor<Self::Locks> {
            panic!()
        }
    }
    #[derive(Default)]
    struct Memory {
        page: u64,
        read: usize,
        output: [u8; 8],
        written: usize,
    }
    impl UserMemory for Memory {
        type Fault = u64;
        fn load(&mut self, at: u64, bytes: &mut [u8]) -> Result<(), Failure<u64>> {
            if at >= self.page {
                return Err(Failure::Page(at));
            }
            assert_eq!(at, 0x1ffc + self.read as u64);
            bytes.copy_from_slice(&8u64.to_le_bytes()[self.read..self.read + bytes.len()]);
            self.read += bytes.len();
            Ok(())
        }
        fn store(&mut self, at: u64, bytes: &[u8]) -> Result<(), Failure<u64>> {
            if at == 0 {
                return Err(Failure::Error(14));
            }
            if at >= self.page {
                return Err(Failure::Page(at));
            }
            assert_eq!(at, 0x2ffc + self.written as u64);
            self.output[self.written..self.written + bytes.len()].copy_from_slice(bytes);
            self.written += bytes.len();
            Ok(())
        }
    }
    #[test]
    fn import_then_transition_then_copy_predecessor_exactly_once() {
        let mut operation = ControlOperation::new(135, [0, 0x1ffc, 0x2ffc, 8, 0, 0], 0);
        let mut memory = Memory {
            page: 0x2000,
            ..Default::default()
        };
        let task = Task(Cell::new(4));
        assert_eq!(
            operation.progress(&mut memory, &task),
            Err(Failure::Page(0x2000))
        );
        assert_eq!(task.0.replace(16), 4);
        memory.page = 0x3000;
        assert_eq!(
            operation.progress(&mut memory, &task),
            Err(Failure::Page(0x3000))
        );
        assert_eq!(task.0.replace(32), 24);
        memory.page = 0x4000;
        assert_eq!(operation.progress(&mut memory, &task), Ok(()));
        assert_eq!(operation.progress(&mut memory, &task), Ok(()));
        assert_eq!(task.0.get(), 32);
        assert_eq!(memory.output, 4u64.to_le_bytes());
        assert_eq!((memory.read, memory.written), (8, 8));
    }
    #[test]
    fn pending_uses_exact_length_and_requires_a_destination_even_at_zero() {
        for (count, expected) in [
            (0, Ok(())),
            (1, Err(Failure::Error(14))),
            (9, Err(Failure::Error(22))),
        ] {
            let mut operation = ControlOperation::new(136, [0, count, 0, 0, 0, 0], 0);
            assert_eq!(
                operation.progress(&mut Memory::default(), &Task(Cell::new(0))),
                expected
            );
        }
        let mut operation = ControlOperation::new(136, [0x2ffc, 1, 0, 0, 0, 0], 0);
        let mut memory = Memory {
            page: 0x3000,
            ..Default::default()
        };
        assert_eq!(operation.progress(&mut memory, &Task(Cell::new(0))), Ok(()));
        assert_eq!(memory.written, 1);
        assert_eq!(memory.output[0], 0x88);
    }
}
