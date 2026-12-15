// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;

pub(in crate::signal) struct Returning {
    frame: FrameState,
    state: GuestState,
    restore: crate::signal::aarch64::Restore<PageFault>,
}
impl Returning {
    pub(super) fn new(
        frame: FrameState,
        state: GuestState,
        config: Option<SmeConfig>,
        sme2: bool,
        registers: Option<&SmeState>,
    ) -> Self {
        Self {
            frame,
            restore: crate::signal::aarch64::Restore::new(state.sp, config, sme2, registers),
            state,
        }
    }
    fn commit(&mut self, complete: bool) -> FrameCommit {
        FrameCommit {
            frame: FrameState {
                actions: self.frame.actions.shared(),
                mask: self.frame.mask,
                frames: self.frame.frames,
                alt_stack: self.frame.alt_stack,
            },
            state: if complete {
                core::mem::take(&mut self.state)
            } else {
                self.state.clone()
            },
            clear_sme: false,
            restored_sme: if complete {
                self.restore.take_result()
            } else {
                self.restore.result()
            },
            returned: true,
        }
    }
    pub(super) fn progress(&mut self, task: &IoTask, memory: &mut impl CpuMemory) -> FrameProgress {
        use crate::user_access::Failure;
        match self
            .restore
            .progress(&mut self.frame, &mut self.state, Some(task), memory)
        {
            Ok(()) => FrameProgress::Complete(self.commit(true)),
            Err(Failure::Page(fault)) => FrameProgress::ReturnPage {
                fault,
                partial: self.commit(false),
            },
            Err(Failure::Error(errno)) => FrameProgress::ReturnError {
                error: Errno(errno),
                // Report the attempted SP, including zero after a failed get_user.
                fault: Fault::bad_frame(self.state.sp, memory),
                partial: self.commit(false),
            },
        }
    }
}
