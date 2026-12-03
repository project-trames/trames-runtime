// SPDX-License-Identifier: GPL-3.0-or-later
//! Native LP64 sigreturn keeps completed scalar effects across page waits.
use super::*;

pub(in crate::signal) struct Returning {
    frame: FrameState,
    state: GuestState,
    restore: Result<super::super::x86_64::Return, MemoryError>,
}
impl Returning {
    pub(super) fn new(frame: FrameState, state: GuestState) -> Self {
        let restore = super::super::x86_64::Return::new(state.regs.rsp);
        Self {
            frame,
            state,
            restore,
        }
    }
    fn snapshot(&self) -> FrameCommit {
        FrameCommit {
            frame: FrameState {
                actions: self.frame.actions.shared(),
                mask: self.frame.mask,
                frames: self.frame.frames,
                alt_stack: self.frame.alt_stack,
            },
            state: self.state.clone(),
            returned: true,
        }
    }
    pub(super) fn progress(&mut self, task: &IoTask, memory: &mut impl CpuMemory) -> FrameProgress {
        let result = match &mut self.restore {
            Ok(restore) => {
                restore.progress_with_mask(&mut self.frame, &mut self.state, memory, |mask| {
                    task.context.lock().unwrap().mask = mask;
                    task.publish_mask(mask);
                })
            }
            Err(_) => Err(MemoryError::InvalidRange),
        };
        match result {
            Ok(_) => FrameProgress::Complete(self.snapshot()),
            Err(MemoryError::Pending(fault)) => FrameProgress::ReturnPage {
                fault,
                partial: self.snapshot(),
            },
            Err(_) => {
                // Linux rt_sigreturn's badframe branch forces SIGSEGV and
                // returns zero through the syscall wrapper. Other completed
                // restores remain visible, but RAX becomes that zero result.
                self.state.regs.rax = 0;
                FrameProgress::ReturnError {
                    error: Errno(14),
                    fault: Fault {
                        signal: 11,
                        code: 128,
                        address: 0,
                    },
                    partial: self.snapshot(),
                }
            }
        }
    }
}

impl IoTask {
    #[allow(clippy::too_many_arguments)]
    pub fn start_frame(
        &self,
        frame: FrameState,
        state: &GuestState,
        sig: u32,
        info: Info,
        action: Action,
        restore_mask: Option<u64>,
        memory: &mut impl CpuMemory,
    ) -> FrameProgress {
        let rseq = self.rseq.begin_signal(state.program_counter());
        let prepared =
            super::super::x86_64::prepare(&frame, state, sig, info, action, restore_mask);
        self.begin_frame_entry(
            Entry::Enter(Entering {
                signal: sig,
                rseq,
                interrupted_pc: None,
                prepared: Some(prepared),
            }),
            memory,
        )
    }
    pub fn start_frame_return(
        &self,
        frame: FrameState,
        state: GuestState,
        memory: &mut impl CpuMemory,
    ) -> FrameProgress {
        self.begin_frame_entry(Entry::Return(Returning::new(frame, state)), memory)
    }
}
impl Signals {
    pub fn enter_pending(
        &mut self,
        state: &mut GuestState,
        memory: &mut impl CpuMemory,
        sig: u32,
        info: Info,
        action: Action,
    ) -> Result<Option<PageFault>, Errno> {
        self.actions.accept_handler(sig, action);
        self.begin_io();
        let progress = self.io.start_frame(
            self.pending_frame_state(),
            state,
            sig,
            info,
            action,
            self.wait_mask,
            memory,
        );
        self.apply_pending_frame(state, progress)
    }
    pub fn return_pending(
        &mut self,
        state: &mut GuestState,
        memory: &mut impl CpuMemory,
    ) -> Result<Option<PageFault>, Errno> {
        self.begin_io();
        let progress =
            self.io
                .start_frame_return(self.pending_frame_state(), state.clone(), memory);
        self.apply_pending_frame(state, progress)
    }
}

#[cfg(test)]
mod tests;
