// SPDX-License-Identifier: GPL-3.0-or-later
//! An event is created only after the original attr and unknown tail finish.
use super::*;
use crate::user_access::View;
use alloc::sync::Arc;
use trames_memory::PageFault;
#[cfg(test)]
mod tests;
struct Owner {
    caller: Arc<IoTask>,
    routes: IoRoutes,
    files: FdFlags,
    factory: DescriptorFactory,
}
pub struct OpenCall {
    owner: Option<Owner>,
    args: [u64; 6],
    cpus: usize,
    input: Input,
    fault: Option<PageFault>,
    result: Option<Result<u64, Errno>>,
}
impl OpenCall {
    pub fn new(
        caller: Arc<IoTask>,
        routes: IoRoutes,
        files: FdFlags,
        factory: DescriptorFactory,
        args: [u64; 6],
        cpus: usize,
    ) -> Self {
        Self {
            owner: Some(Owner {
                caller,
                routes,
                files,
                factory,
            }),
            args,
            cpus,
            input: Input::new(args),
            fault: None,
            result: None,
        }
    }
    pub fn fault(&self) -> Option<PageFault> {
        self.fault.clone()
    }
    pub fn ready(&self) -> bool {
        self.fault.as_ref().is_none_or(|fault| fault.wait.ready())
    }
    pub fn cancel(&mut self) {
        let _ = self.complete(Err(Errno(4)));
    }
    fn complete(&mut self, result: Result<u64, Errno>) -> Option<Result<u64, Errno>> {
        self.owner = None;
        self.fault = None;
        self.result = Some(result);
        Some(result)
    }
    pub fn check(&mut self, memory: &mut impl CpuMemory) -> Option<Result<u64, Errno>> {
        if let Some(result) = self.result {
            return Some(result);
        }
        self.fault = None;
        let attr = match self.input.progress(&mut View(memory)) {
            Ok(attr) => attr,
            Err(Failure::Error(errno)) => return self.complete(Err(Errno(errno))),
            Err(Failure::Page(fault)) => {
                self.fault = Some(fault);
                return None;
            }
        };
        let owner = self.owner.as_ref().unwrap();
        let result = owner.routes.perf_open_attr(
            &owner.caller,
            &owner.files,
            &owner.factory,
            self.args,
            self.cpus,
            attr.into(),
        );
        self.complete(result)
    }
}
