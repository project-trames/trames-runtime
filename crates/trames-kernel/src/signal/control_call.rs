// SPDX-License-Identifier: GPL-3.0-or-later
//! Retain the original task and action table while a signal control waits.
use super::*;
use crate::user_access::{Failure, View};
use alloc::sync::Arc;
use trames_memory::PageFault;

pub type ControlCall = ControlCallFor<trames_execution::Aarch64Abi>;
pub struct ControlCallFor<A: trames_memory::UserAbi> {
    abi: core::marker::PhantomData<A>,
    operation: ControlOperation,
    actions: Actions,
    directory: Arc<IoDirectory>,
    original: Option<(Arc<IoTask>, u64)>,
    fault: Option<PageFault>,
}

impl<A: trames_memory::UserAbi> ControlCallFor<A> {
    pub fn new(
        number: u32,
        args: [u64; 6],
        sp: u64,
        actions: Actions,
        directory: Arc<IoDirectory>,
    ) -> Self {
        Self {
            abi: core::marker::PhantomData,
            operation: ControlOperation::new(number, args, sp),
            actions,
            directory,
            original: None,
            fault: None,
        }
    }
    pub fn fault(&self) -> Option<PageFault> {
        self.fault.clone()
    }
    pub fn ready(&self) -> bool {
        self.fault.as_ref().is_none_or(|fault| fault.wait.ready())
    }
    pub fn cancel(&mut self) {
        self.original = None;
        self.fault = None;
        self.operation.cancel();
    }
    pub fn check(
        &mut self,
        task: &Arc<IoTask>,
        memory: &mut impl CpuMemory,
    ) -> Option<Result<u64, Errno>> {
        if let Some(result) = self.operation.result() {
            return Some(result.map(|()| 0).map_err(Errno));
        }
        // rt_sigprocmask samples its predecessor before importing nset.
        let (task, entry_mask) = self
            .original
            .get_or_insert_with(|| (task.clone(), task.mask()));
        let owner = Owner::<A> {
            task,
            entry_mask: *entry_mask,
            actions: &self.actions,
            directory: &self.directory,
            abi: self.abi,
        };
        let result = A::with_user(memory, |memory| {
            self.operation.progress(&mut View(memory), &owner)
        });
        if let Err(Failure::Page(fault)) = result {
            self.fault = Some(fault);
            return None;
        }
        self.original = None;
        self.fault = None;
        self.operation
            .result()
            .map(|result| result.map(|()| 0).map_err(Errno))
    }
}
struct Owner<'a, A> {
    task: &'a IoTask,
    entry_mask: u64,
    actions: &'a Actions,
    directory: &'a IoDirectory,
    abi: core::marker::PhantomData<A>,
}
impl<A: trames_memory::UserAbi> Controls for Owner<'_, A> {
    type Locks = crate::sync::TaskLocks;
    fn action(&self, signal: usize, next: Option<Action>) -> Action {
        let task = self.task;
        self.actions.exchange(signal, next, |action| {
            if ignored(signal as u32, action)
                && !self.directory.discard_process(task.tgid(), signal as u32)
            {
                task.inbox.discard(signal as u32);
                task.process().discard(signal as u32);
            }
        })
    }
    fn mask(&self, input: MaskInput) -> u64 {
        if let Some(mask) = input.apply(self.task.mask()) {
            self.task.context.lock().unwrap().mask = mask;
            self.task.publish_mask(mask);
        }
        self.entry_mask
    }
    fn stack(&self, sp: u64, next: Option<AltStack>) -> Result<AltStack, u32> {
        self.task
            .context
            .lock()
            .unwrap()
            .alt_stack
            .update::<A>(sp, next)
    }
    fn pending(&self) -> u64 {
        self.task.pending_bits() & self.task.mask()
    }
    fn rseq(&self) -> &crate::rseq::Rseq {
        &self.task.rseq
    }
}
