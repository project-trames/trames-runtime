// SPDX-License-Identifier: GPL-3.0-or-later
//! Accepted handler entry on the original task, including rseq's user copies.
use super::*;
use crate::GuestState;
#[cfg(feature = "guest-amd64")]
use trames_execution::ArchitecturalState;
#[cfg(not(feature = "guest-amd64"))]
use trames_execution::{SmeConfig, SmeState};
use trames_memory::PageFault;
use trames_memory::UserAbi;

pub struct FrameCommit {
    pub frame: FrameState,
    pub state: GuestState,
    #[cfg(not(feature = "guest-amd64"))]
    pub clear_sme: bool,
    #[cfg(not(feature = "guest-amd64"))]
    pub restored_sme: Option<Option<Box<SmeState>>>,
    pub returned: bool,
}
#[allow(clippy::large_enum_variant)] // The successful original CPU state moves directly to its executor.
pub enum FrameProgress {
    Complete(FrameCommit),
    Page(PageFault),
    EntryPage {
        fault: PageFault,
        pc: u64,
    },
    ReturnPage {
        fault: PageFault,
        partial: FrameCommit,
    },
    Rseq(crate::rseq::ResumeProgress),
    Error {
        error: Errno,
        signal: u32,
        pc: Option<u64>,
    },
    ReturnError {
        error: Errno,
        fault: Fault,
        partial: FrameCommit,
    },
}
#[allow(clippy::large_enum_variant)] // Original CPU state stays inline in the task's owned continuation.
pub(super) enum Entry {
    Enter(Entering),
    Return(Returning),
    Rseq(crate::rseq::Resume),
}
type Entering = HandlerEntry<PreparedFrame>;
impl Entering {
    fn progress(&mut self, task: &IoTask, memory: &mut impl CpuMemory) -> FrameProgress {
        use crate::user_access::{Failure, View};
        match self.advance(&task.rseq, &mut View(memory)) {
            Ok(prepared) => FrameProgress::Complete(prepared.finish()),
            Err(Failure::Page(fault)) => match self.interrupted_pc() {
                Some(pc) => FrameProgress::EntryPage { fault, pc },
                None => FrameProgress::Page(fault),
            },
            Err(Failure::Error(errno)) => FrameProgress::Error {
                error: Errno(errno),
                signal: self.signal(),
                pc: self.interrupted_pc(),
            },
        }
    }
}
#[cfg(not(feature = "guest-amd64"))]
mod aarch64;
#[cfg(feature = "guest-amd64")]
mod x86_64;
#[cfg(not(feature = "guest-amd64"))]
use aarch64::Returning;
#[cfg(feature = "guest-amd64")]
use x86_64::Returning;
impl Entry {
    fn progress(&mut self, task: &IoTask, memory: &mut impl CpuMemory) -> FrameProgress {
        match self {
            Self::Enter(entry) => entry.progress(task, memory),
            Self::Return(entry) => entry.progress(task, memory),
            Self::Rseq(resume) => FrameProgress::Rseq(match resume.progress(&task.rseq, memory) {
                Ok(pc) => crate::rseq::ResumeProgress::Complete(pc),
                Err(crate::rseq::ResumeError::Page(fault)) => crate::rseq::ResumeProgress::Page {
                    fault,
                    pc: resume.pc(),
                },
                Err(crate::rseq::ResumeError::Error(error)) => crate::rseq::ResumeProgress::Error {
                    error,
                    pc: resume.pc(),
                },
            }),
        }
    }
}
impl FrameProgress {
    fn pending(&self) -> bool {
        matches!(
            self,
            Self::Page(_)
                | Self::EntryPage { .. }
                | Self::ReturnPage { .. }
                | Self::Rseq(crate::rseq::ResumeProgress::Page { .. })
        )
    }
}
impl IoTask {
    pub fn start_rseq_resume(
        &self,
        pc: u64,
        cpu: u32,
        memory: &mut impl CpuMemory,
    ) -> Option<FrameProgress> {
        let resume = self.rseq.begin_resume(pc, cpu)?;
        Some(self.begin_frame_entry(Entry::Rseq(resume), memory))
    }
    #[cfg(not(feature = "guest-amd64"))]
    #[allow(clippy::too_many_arguments)]
    pub fn start_frame(
        &self,
        frame: FrameState,
        state: &GuestState,
        sig: u32,
        info: Info,
        action: Action,
        sme: Option<(SmeConfig, Option<&SmeState>, bool)>,
        restore_mask: Option<u64>,
        memory: &mut impl CpuMemory,
    ) -> FrameProgress {
        let rseq = self.rseq.begin_signal(state.pc);
        let prepared = frame.prepare_sme_restoring(state, sig, info, action, sme, restore_mask);
        self.begin_frame_entry(
            Entry::Enter(Entering::new(sig, memory.guest_va_limit(), rseq, prepared)),
            memory,
        )
    }
    #[cfg(not(feature = "guest-amd64"))]
    pub fn start_frame_return(
        &self,
        frame: FrameState,
        state: GuestState,
        config: Option<SmeConfig>,
        sme2: bool,
        registers: Option<&SmeState>,
        memory: &mut impl CpuMemory,
    ) -> FrameProgress {
        self.begin_frame_entry(
            Entry::Return(Returning::new(frame, state, config, sme2, registers)),
            memory,
        )
    }
    fn begin_frame_entry(&self, mut entry: Entry, memory: &mut impl CpuMemory) -> FrameProgress {
        assert!(
            !self.has_pending_frame(),
            "one original signal boundary per task"
        );
        let result = crate::GuestAbi::with_user(memory, |memory| entry.progress(self, memory));
        if result.pending() {
            self.frame.park(Box::new(entry));
        }
        result
    }
    pub fn has_pending_frame(&self) -> bool {
        self.frame.pending()
    }
    pub fn resume_frame(&self, memory: &mut impl CpuMemory) -> Option<FrameProgress> {
        self.frame.resume(|entry| {
            let result = crate::GuestAbi::with_user(memory, |memory| entry.progress(self, memory));
            let pending = result.pending();
            (result, pending)
        })
    }
    pub fn discard_frame(&self) {
        self.frame.discard();
    }
}
