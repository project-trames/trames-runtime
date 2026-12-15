// SPDX-License-Identifier: GPL-3.0-or-later
//! Hosted signal task, process namespace and clock for a shared wait.
use super::*;
use crate::user_access::{Failure, View};
use alloc::sync::Arc;
use trames_shared::time::Instant;

pub struct WaitCall {
    operation: WaitOperation<Instant>,
    fault: Option<trames_memory::PageFault>,
}
impl WaitCall {
    pub fn new(number: u32, args: [u64; 6]) -> Self {
        Self {
            operation: WaitOperation::new(number, args),
            fault: None,
        }
    }
    pub fn accepted(request: SignalWait) -> Self {
        Self {
            operation: WaitOperation::accepted(request),
            fault: None,
        }
    }
    pub fn deadline(&self) -> Option<Instant> {
        self.pending_request()?.deadline()
    }
    pub fn interruptible(&self) -> bool {
        self.fault.is_none() && self.operation.interruptible()
    }
    pub fn fault(&self) -> Option<trames_memory::PageFault> {
        self.fault.clone()
    }
    pub fn pending_request(&self) -> Option<SignalWait> {
        self.operation.request().filter(|_| self.fault.is_none())
    }
    pub fn ready(&self, task: &IoTask) -> bool {
        self.fault.as_ref().is_none_or(|fault| fault.wait.ready())
            && self
                .pending_request()
                .is_none_or(|request| request.ready(task))
    }
    pub fn check(
        &mut self,
        task: &Arc<IoTask>,
        memory: &mut impl CpuMemory,
        namespace: &trames_vfs::PidNamespace,
    ) -> Option<Result<u64, Errno>> {
        self.fault = None;
        match self.operation.progress(
            &mut View(memory),
            |delay| Instant::now().checked_add(delay),
            |mask| {
                // The caught handler or actual user return restores the mask.
                trames_vfs::TaskSignal::temporary_mask(task.clone(), mask)
                    .expect("original signal task authority")
                    .interrupted();
            },
            |mask| task.dequeue(mask),
            |pid| namespace.local(pid),
            |deadline| deadline <= Instant::now(),
        ) {
            Ok(result) => result.map(Ok),
            Err(Failure::Error(errno)) => Some(Err(Errno(errno))),
            Err(Failure::Page(page)) => {
                self.fault = Some(page);
                None
            }
        }
    }
}
