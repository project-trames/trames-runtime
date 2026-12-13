// SPDX-License-Identifier: GPL-3.0-or-later
//! Adapt the original faultable memory view without adding access policy.
use super::*;
pub use crate::user_copy::CopyError as ResumeError;
use trames_memory::{CpuMemory, PageFault};
use trames_vfs::Errno;
pub type Rseq = RseqFor<crate::sync::Hosted>;
pub enum ResumeProgress {
    Complete(u64),
    Page { fault: PageFault, pc: u64 },
    Error { error: Errno, pc: u64 },
}

use crate::user_access::View;
fn convert(error: Failure<PageFault>) -> ResumeError {
    match error {
        Failure::Page(fault) => ResumeError::Page(fault),
        Failure::Error(n) => ResumeError::Error(Errno(n)),
    }
}
impl Call {
    pub fn progress(
        &mut self,
        task: &Rseq,
        memory: &mut impl CpuMemory,
    ) -> Result<(), ResumeError> {
        self.advance(task, &mut View(memory)).map_err(convert)
    }
}
impl Resume {
    pub fn progress(
        &mut self,
        task: &Rseq,
        memory: &mut impl CpuMemory,
    ) -> Result<u64, ResumeError> {
        self.advance(task, &mut View(memory)).map_err(convert)
    }
}
fn immediate(error: ResumeError) -> Errno {
    match error {
        ResumeError::Page(_) => Errno(14),
        ResumeError::Error(error) => error,
    }
}

impl Rseq {
    pub fn call(&self, memory: &mut impl CpuMemory, args: [u64; 6]) -> Result<u64, Errno> {
        Call::new(args)
            .progress(self, memory)
            .map(|()| 0)
            .map_err(immediate)
    }
    pub fn resume(&self, memory: &mut impl CpuMemory, pc: u64, cpu: u32) -> Result<u64, Errno> {
        self.resume_event(memory, pc, self.begin_resume(pc, cpu))
    }
    pub fn signal(&self, memory: &mut impl CpuMemory, pc: u64) -> Result<u64, Errno> {
        self.resume_event(memory, pc, self.begin_signal(pc))
    }
    fn resume_event(
        &self,
        memory: &mut impl CpuMemory,
        pc: u64,
        resume: Option<Resume>,
    ) -> Result<u64, Errno> {
        let Some(mut resume) = resume else {
            return Ok(pc);
        };
        resume.progress(self, memory).map_err(immediate)
    }
}
