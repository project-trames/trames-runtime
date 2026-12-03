// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;

pub(in crate::signal) struct Returning {
    frame: FrameState,
    state: GuestState,
    address: u64,
    gprs: super::super::return_gprs::Gprs,
    phase: u8,
    floating: super::super::return_fp::Floating,
    copies: crate::user_copy::Copies,
}
impl Returning {
    pub(super) fn new(
        frame: FrameState,
        state: GuestState,
        config: Option<SmeConfig>,
        sme2: bool,
        registers: Option<&SmeState>,
    ) -> Self {
        let address = state.sp;
        Self {
            frame,
            state,
            address,
            gprs: super::super::return_gprs::Gprs::new(address),
            phase: 0,
            floating: super::super::return_fp::Floating::new(address, config, sme2, registers),
            copies: Default::default(),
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
            clear_sme: false,
            restored_sme: self.floating.result(),
            returned: true,
        }
    }
    pub(super) fn progress(&mut self, task: &IoTask, memory: &mut impl CpuMemory) -> FrameProgress {
        use crate::user_copy::CopyError;
        loop {
            let result = match self.phase {
                0 => self
                    .gprs
                    .progress(&mut self.frame, &mut self.state, Some(task), memory),
                1 => self.floating.progress(&mut self.state, memory),
                2 => self.copies.run(memory, |view| {
                    self.frame.restore_stack(&self.state, view, self.address)
                }),
                _ => {
                    return FrameProgress::Complete(FrameCommit {
                        frame: FrameState {
                            actions: self.frame.actions.shared(),
                            mask: self.frame.mask,
                            frames: self.frame.frames,
                            alt_stack: self.frame.alt_stack,
                        },
                        state: std::mem::take(&mut self.state),
                        restored_sme: self.floating.take_result(),
                        clear_sme: false,
                        returned: true,
                    })
                }
            };
            match result {
                Ok(()) => {
                    self.phase += 1;
                    self.copies = Default::default();
                }
                Err(CopyError::Page(fault)) => {
                    return FrameProgress::ReturnPage {
                        fault,
                        partial: self.snapshot(),
                    }
                }
                Err(CopyError::Error(error)) => {
                    return FrameProgress::ReturnError {
                        error,
                        // arm64 rt_sigreturn reports regs->sp after attempting
                        // all scalar restores, including a failed get_user's
                        // zeroed SP. The frame pointer only locates copy input.
                        fault: Fault::bad_frame(self.state.sp, memory),
                        partial: self.snapshot(),
                    };
                }
            }
        }
    }
}
