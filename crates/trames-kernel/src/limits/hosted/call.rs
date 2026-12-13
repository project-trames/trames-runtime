// SPDX-License-Identifier: GPL-3.0-or-later
//! User input precedes target lookup; the original limit exchange precedes
//! faultable copyout. No limit/directory lock survives either user copy.
#[cfg(test)]
use super::super::transfer::encode;
use super::*;
use crate::user_access::{Failure, View};
use trames_memory::PageFault;
#[cfg(test)]
mod tests;

pub(super) fn immediate(
    number: u32,
    args: [u64; 6],
    memory: &mut impl CpuMemory,
    exchange: impl FnOnce(u64, Option<Pair>) -> Result<Pair, Errno>,
) -> Result<u64, Errno> {
    Transfer::new(number, args)
        .advance(&mut View(memory), |resource, next| {
            exchange(resource, next).map_err(|e| e.0)
        })
        .map(|()| 0)
        .map_err(|error| match error {
            Failure::Error(n) => Errno(n),
            Failure::Page(_) => Errno(14),
        })
}

pub struct Call {
    authority: Option<Authority>,
    number: u32,
    args: [u64; 6],
    transfer: Transfer,
    target: Option<Arc<Limits>>,
    fault: Option<PageFault>,
    result: Option<Result<u64, Errno>>,
}
impl Call {
    pub fn new(authority: Authority, number: u32, args: [u64; 6]) -> Self {
        Self {
            authority: Some(authority),
            number,
            args,
            transfer: Transfer::new(number, args),
            target: None,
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
        let _ = self.finish(Err(Errno(4)));
    }
    fn finish(&mut self, result: Result<u64, Errno>) -> Option<Result<u64, Errno>> {
        self.authority = None;
        self.target = None;
        self.fault = None;
        self.result = Some(result);
        Some(result)
    }
    pub fn check(&mut self, memory: &mut impl CpuMemory) -> Option<Result<u64, Errno>> {
        if let Some(result) = self.result {
            return Some(result);
        }
        self.fault = None;
        let result = self.transfer.advance(&mut View(memory), |resource, next| {
            let authority = self.authority.as_ref().unwrap();
            let pid = authority
                .resolve_pid(self.number, self.args)
                .map_err(|e| e.0)?;
            let target = authority.target(pid).map_err(|e| e.0)?;
            let previous = target
                .exchange(
                    resource,
                    next,
                    authority.fixed,
                    authority.credentials.has_cap(capabilities::SYS_RESOURCE),
                )
                .map_err(|e| e.0)?;
            self.target = Some(target);
            Ok(previous)
        });
        match result {
            Ok(()) => self.finish(Ok(0)),
            Err(Failure::Error(n)) => self.finish(Err(Errno(n))),
            Err(Failure::Page(fault)) => {
                self.fault = Some(fault);
                None
            }
        }
    }
}
