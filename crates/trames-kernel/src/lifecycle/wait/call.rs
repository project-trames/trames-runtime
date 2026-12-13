// SPDX-License-Identifier: GPL-3.0-or-later
//! A sleeping child wait has one owner. Once an event has been consumed,
//! only copyout can resume, even if a signal arrives or the task migrates.
use super::{output::Output, Wait};
use crate::user_access::{Failure, UserMemory};

pub struct Call<B>(Phase<B>);

enum Phase<B> {
    Waiting(Wait, Option<B>),
    Rejected(u32, [u64; 6], u32),
    Writing([u64; 6], Output),
}

impl<B> Call<B> {
    pub fn accepted(request: Wait) -> Self {
        Self(Phase::Waiting(request, None))
    }

    pub fn rejected(number: u32, args: [u64; 6], errno: u32) -> Self {
        Self(Phase::Rejected(number, args, errno))
    }

    pub fn arguments(&self) -> [u64; 6] {
        match &self.0 {
            Phase::Waiting(request, _) => request.args,
            Phase::Rejected(_, args, _) | Phase::Writing(args, _) => *args,
        }
    }

    pub fn interruptible(&self) -> bool {
        !matches!(self.0, Phase::Writing(..))
    }

    pub fn waiting(&self) -> Option<(&Wait, Option<&B>)> {
        match &self.0 {
            Phase::Waiting(request, binding) => Some((request, binding.as_ref())),
            _ => None,
        }
    }

    /// A second attempt uses the original family, namespace and group.
    /// Release those handles before the first potentially faulting store.
    pub fn check<M: UserMemory>(
        &mut self,
        bind: impl FnOnce() -> B,
        select: impl FnOnce(&B, Wait) -> Option<Output>,
        memory: &mut M,
    ) -> Option<Result<u64, Failure<M::Fault>>> {
        match &mut self.0 {
            Phase::Waiting(request, binding) => {
                let output = select(binding.get_or_insert_with(bind), *request)?;
                self.0 = Phase::Writing(request.args, output);
            }
            Phase::Rejected(number, args, errno) => {
                self.0 = Phase::Writing(*args, Output::empty(*number, *args, Err(*errno)));
            }
            Phase::Writing(..) => {}
        }
        Some(self.copy(memory))
    }

    pub fn interrupt<M: UserMemory>(&mut self, memory: &mut M) -> Result<u64, Failure<M::Fault>> {
        let number = match &self.0 {
            Phase::Waiting(request, _) => request.number,
            Phase::Rejected(number, ..) => *number,
            Phase::Writing(..) => return self.copy(memory),
        };
        let args = self.arguments();
        self.0 = Phase::Writing(args, Output::empty(number, args, Err(4)));
        self.copy(memory)
    }

    fn copy<M: UserMemory>(&mut self, memory: &mut M) -> Result<u64, Failure<M::Fault>> {
        let Phase::Writing(_, output) = &mut self.0 else {
            unreachable!()
        };
        output.progress(memory)
    }
}
