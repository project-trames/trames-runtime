// SPDX-License-Identifier: GPL-3.0-or-later
//! Original metadata snapshots; only their user copies can wait or resume.
use crate::files::Errno;
#[cfg(feature = "hosted")]
use crate::{
    children::Children,
    signal::{IoRoutes, IoTask},
    usage,
};
use trames_memory::{CpuMemory, PageFault};
use trames_shared::time::Instant;
#[cfg(all(test, feature = "hosted"))]
mod tests;
use super::Snapshot;
use crate::user_access::{Failure, View};

pub struct Call {
    output: Snapshot,
    started: Instant,
    fault: Option<PageFault>,
}
impl Call {
    #[cfg(feature = "hosted")]
    pub fn new(
        number: u32,
        args: [u64; 6],
        started: Instant,
        task: &IoTask,
        children: &Children,
        routes: &IoRoutes,
    ) -> Result<Self, Errno> {
        let output = Snapshot::new(
            number,
            args,
            |pid| routes.robust_head(task, pid).map_err(|e| e.0),
            || (task.lifecycle().cpu_time(), children.usage().cpu),
            |scope| usage::observe(task, children, scope),
        )
        .map_err(Errno)?;
        Ok(Self::from_snapshot(output, started))
    }
    /// Capture task metadata once, before the first faultable user store.
    pub fn from_snapshot(output: Snapshot, started: Instant) -> Self {
        Self {
            output,
            started,
            fault: None,
        }
    }
    pub fn ready(&self) -> bool {
        self.fault.as_ref().is_none_or(|fault| fault.wait.ready())
    }
    pub fn fault(&self) -> Option<PageFault> {
        self.fault.clone()
    }
    pub fn cancel(&mut self) {
        self.fault = None;
        self.output.cancel();
    }
    pub fn check(&mut self, memory: &mut impl CpuMemory) -> Option<Result<u64, Errno>> {
        self.fault = None;
        match self
            .output
            .advance(&mut View(memory), || self.started.elapsed())
        {
            Ok(value) => Some(Ok(value)),
            Err(Failure::Page(fault)) => {
                self.fault = Some(fault);
                None
            }
            Err(Failure::Error(n)) => Some(Err(Errno(n))),
        }
    }
}
