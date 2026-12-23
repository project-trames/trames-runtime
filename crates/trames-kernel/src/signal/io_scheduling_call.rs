// SPDX-License-Identifier: GPL-3.0-or-later
//! The accepted scheduling input precedes task lookup and one policy update.
//! Snapshot output and an original affinity departure have independent waits.
use super::*;
use crate::user_copy::CopyError;
use trames_memory::PageFault;
#[cfg(test)]
#[path = "io_scheduling_copy_tests.rs"]
mod tests;

use crate::scheduling::Import;
pub(super) use crate::scheduling::Input;
use crate::user_access::{Failure, View};
impl Input {
    pub(super) fn read(
        cpus: usize,
        number: u32,
        args: [u64; 6],
        memory: &impl CpuMemory,
    ) -> Result<Self, Errno> {
        Import::new(cpus)
            .read(number, args, |at, bytes| {
                memory
                    .read(at, bytes)
                    .map_err(|_| Failure::<core::convert::Infallible>::Error(14))
            })
            .map_err(|error| match error {
                Failure::Error(n) => Errno(n),
                Failure::Page(never) => match never {},
            })
    }
}
pub(super) struct Prepared {
    pub output: Output,
    pub value: Result<u64, Errno>,
    pub migration: Option<Arc<crate::completion::Completion>>,
    pub size_error: bool,
}
struct Owner {
    source: Arc<IoTask>,
    routes: IoRoutes,
}
pub struct Call {
    owner: Option<Owner>,
    cpus: usize,
    number: u32,
    args: [u64; 6],
    input: Import,
    prepared: Option<Prepared>,
    fault: Option<PageFault>,
    result: Option<Result<u64, Errno>>,
}
impl Call {
    pub fn new(
        source: Arc<IoTask>,
        routes: IoRoutes,
        cpus: usize,
        number: u32,
        args: [u64; 6],
    ) -> Self {
        Self {
            owner: Some(Owner { source, routes }),
            cpus,
            number,
            args,
            input: Import::new(cpus),
            prepared: None,
            fault: None,
            result: None,
        }
    }
    pub fn fault(&self) -> Option<PageFault> {
        self.fault.clone()
    }
    pub fn completion(&self) -> Option<Arc<crate::completion::Completion>> {
        self.prepared.as_ref()?.migration.clone()
    }
    pub fn ready(&self) -> bool {
        self.fault.as_ref().is_none_or(|fault| fault.wait.ready())
            && self
                .prepared
                .as_ref()
                .and_then(|p| p.migration.as_ref())
                .is_none_or(|wait| wait.finished())
    }
    pub fn cancel(&mut self) {
        let _ = self.complete(Err(Errno(4)));
    }
    fn complete(&mut self, result: Result<u64, Errno>) -> Option<Result<u64, Errno>> {
        self.prepared = None;
        self.owner = None;
        self.input = Default::default();
        self.fault = None;
        self.result = Some(result);
        Some(result)
    }
    pub fn check(&mut self, memory: &mut impl CpuMemory) -> Option<Result<u64, Errno>> {
        if let Some(result) = self.result {
            return Some(result);
        }
        self.fault = None;
        match self.progress(memory) {
            Ok(Some(value)) => self.complete(value),
            Ok(None) => None,
            Err(CopyError::Error(error)) => self.complete(Err(error)),
            Err(CopyError::Page(fault)) => {
                self.fault = Some(fault);
                None
            }
        }
    }
    fn progress(
        &mut self,
        memory: &mut impl CpuMemory,
    ) -> Result<Option<Result<u64, Errno>>, CopyError> {
        let owner = self.owner.as_ref().unwrap();
        if self.prepared.is_none() {
            let input = self
                .input
                .progress(self.number, self.args, &mut View(memory))?;
            self.prepared = Some(owner.routes.scheduling_prepared(
                &owner.source,
                self.cpus,
                self.number,
                self.args,
                input,
            ));
            self.input = Default::default();
        }
        let prepared = self.prepared.as_mut().unwrap();
        match prepared.output.progress(&mut View(memory)) {
            Ok(()) => {}
            Err(Failure::Page(fault)) => return Err(CopyError::Page(fault)),
            Err(_) if !prepared.size_error => return Err(CopyError::Error(Errno(14))),
            Err(_) => {}
        }
        if prepared
            .migration
            .as_ref()
            .is_some_and(|wait| !wait.finished())
        {
            return Ok(None);
        }
        Ok(Some(prepared.value))
    }
}
