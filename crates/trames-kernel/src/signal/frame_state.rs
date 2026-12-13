// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared signal ownership; the retained architectural state is selected at build time.
use super::*;
#[cfg(feature = "hosted")]
use trames_execution::ArchitecturalState;
#[cfg(feature = "hosted")]
pub type FrameState = SignalFrame<std::sync::Mutex<ActionTable>>;

pub struct SignalFrame<L> {
    pub actions: Sighand<L>,
    pub mask: u64,
    pub frames: u32,
    pub alt_stack: AltStack,
}
#[cfg(feature = "hosted")]
impl Signals {
    pub fn pending_frame_state(&self) -> FrameState {
        self.frame_state()
    }
    pub fn commit_pending_frame(&mut self, frame: FrameState) {
        self.wait_mask = None;
        self.commit_frame(frame);
        self.begin_io();
    }
    pub fn commit_partial_frame(&mut self, frame: FrameState) {
        self.commit_frame(frame);
        let mut context = self.io.context.lock().unwrap();
        context.mask = self.mask;
        context.frames = self.frames;
        context.alt_stack = self.alt_stack;
    }
    pub fn resume_frame(
        &mut self,
        state: &mut crate::GuestState,
        memory: &mut impl CpuMemory,
    ) -> Result<Option<trames_memory::PageFault>, Errno> {
        let progress = self
            .io
            .resume_frame(memory)
            .expect("accepted original handler frame");
        self.apply_pending_frame(state, progress)
    }
    pub(super) fn apply_pending_frame(
        &mut self,
        state: &mut crate::GuestState,
        progress: super::FrameProgress,
    ) -> Result<Option<trames_memory::PageFault>, Errno> {
        match progress {
            super::FrameProgress::Complete(completed) => {
                *state = completed.state;
                self.commit_pending_frame(completed.frame);
                Ok(None)
            }
            super::FrameProgress::Page(fault) => Ok(Some(fault)),
            super::FrameProgress::EntryPage { fault, pc } => {
                state.set_program_counter(pc);
                Ok(Some(fault))
            }
            super::FrameProgress::Rseq(progress) => match progress {
                crate::rseq::ResumeProgress::Complete(pc) => {
                    state.set_program_counter(pc);
                    Ok(None)
                }
                crate::rseq::ResumeProgress::Page { fault, pc } => {
                    state.set_program_counter(pc);
                    Ok(Some(fault))
                }
                crate::rseq::ResumeProgress::Error { error, pc } => {
                    state.set_program_counter(pc);
                    self.actions.force_frame_signal(
                        &self.io,
                        None,
                        Fault {
                            signal: 11,
                            code: 128,
                            address: 0,
                        },
                    );
                    self.finish_io();
                    Err(error)
                }
            },
            super::FrameProgress::ReturnPage { fault, partial } => {
                *state = partial.state;
                self.commit_partial_frame(partial.frame);
                Ok(Some(fault))
            }
            super::FrameProgress::Error { error, signal, pc } => {
                if let Some(pc) = pc {
                    state.set_program_counter(pc);
                }
                self.actions.failed_frame(&self.io, signal);
                self.finish_io();
                Err(error)
            }
            super::FrameProgress::ReturnError {
                error,
                fault,
                partial,
            } => {
                *state = partial.state;
                self.commit_partial_frame(partial.frame);
                self.actions.force_frame_signal(&self.io, None, fault);
                self.finish_io();
                Err(error)
            }
        }
    }
    pub(super) fn frame_state(&self) -> FrameState {
        FrameState {
            actions: self.actions.shared(),
            mask: self.mask,
            frames: self.frames,
            alt_stack: self.alt_stack,
        }
    }
    pub(super) fn commit_frame(&mut self, frame: FrameState) {
        self.set_mask(frame.mask);
        self.frames = frame.frames;
        self.alt_stack = frame.alt_stack;
    }
}
