// SPDX-License-Identifier: GPL-3.0-or-later
//! ARM64 rt_sigreturn. Each phase commits only its own accepted fields.
//! The original stack address survives restoration of the user's SP.
use super::{
    aarch64::{Gprs, VectorRestore},
    AltStack, SignalFrame,
};
use crate::user_access::{Cursor, Failure};
use alloc::boxed::Box;
use trames_execution::{Aarch64Abi, Aarch64State, SmeConfig, SmeState};

enum Phase {
    Scalars,
    Vectors,
    Stack,
    Done,
}
pub struct Restore<F> {
    address: u64,
    phase: Phase,
    gprs: Gprs,
    vectors: VectorRestore<F>,
    stack: [u8; 24],
    copied: Cursor,
}
impl<F: Clone> Restore<F> {
    pub fn new(
        address: u64,
        config: Option<SmeConfig>,
        sme2: bool,
        registers: Option<&SmeState>,
    ) -> Self {
        Self {
            address,
            phase: Phase::Scalars,
            gprs: Gprs::new(address),
            vectors: VectorRestore::new(address, config, sme2, registers),
            stack: [0; 24],
            copied: Cursor::default(),
        }
    }
    pub fn result(&self) -> Option<Option<Box<SmeState>>> {
        self.vectors.result()
    }
    pub fn take_result(&mut self) -> Option<Option<Box<SmeState>>> {
        self.vectors.take_result()
    }
    pub fn resume<L>(
        &mut self,
        frame: &mut SignalFrame<L>,
        state: &mut Aarch64State,
        read: impl FnMut(u64, &mut [u8]) -> Result<(), Failure<F>>,
        publish_mask: impl FnMut(u64),
    ) -> Result<(), Failure<F>> {
        self.resume_with(
            frame,
            state,
            true,
            read,
            |read, at| {
                let mut bytes = [0; 8];
                read(at, &mut bytes)?;
                Ok(bytes)
            },
            publish_mask,
        )
    }
    fn resume_with<L, R: FnMut(u64, &mut [u8]) -> Result<(), Failure<F>>>(
        &mut self,
        frame: &mut SignalFrame<L>,
        state: &mut Aarch64State,
        retain: bool,
        mut read: R,
        mut scalar: impl FnMut(&mut R, u64) -> Result<[u8; 8], Failure<F>>,
        publish_mask: impl FnMut(u64),
    ) -> Result<(), Failure<F>> {
        if matches!(self.phase, Phase::Scalars) {
            self.gprs
                .resume(frame, state, |at| scalar(&mut read, at), publish_mask)?;
            self.phase = Phase::Vectors;
        }
        if matches!(self.phase, Phase::Vectors) {
            self.vectors.resume_with(state, retain, &mut read)?;
            self.phase = Phase::Stack;
        }
        if matches!(self.phase, Phase::Stack) {
            self.copied
                .load_with(self.address + 144, &mut self.stack, read)?;
            // A failed copy is fatal, but Linux ignores sigaltstack policy
            // errors while restoring a successfully imported stack.
            let _ = frame
                .alt_stack
                .update::<Aarch64Abi>(state.sp, Some(AltStack::decode(self.stack)));
            frame.frames = frame.frames.saturating_sub(1);
            self.phase = Phase::Done;
        }
        Ok(())
    }
}

#[cfg(all(feature = "hosted", not(feature = "guest-amd64")))]
impl Restore<trames_memory::PageFault> {
    pub(super) fn progress(
        &mut self,
        frame: &mut super::FrameState,
        state: &mut Aarch64State,
        task: Option<&super::IoTask>,
        memory: &impl trames_memory::CpuMemory,
    ) -> Result<(), Failure<trames_memory::PageFault>> {
        let access = |e| match e {
            trames_memory::MemoryError::Pending(fault) => Failure::Page(fault),
            _ => Failure::Error(14),
        };
        self.resume_with(
            frame,
            state,
            memory.async_faults_possible(),
            |at, bytes| memory.read(at, bytes).map_err(access),
            |_, at| memory.read_array::<8>(at).map_err(access),
            |mask| {
                if let Some(task) = task {
                    task.context.lock().unwrap().mask = mask;
                    task.publish_mask(mask);
                }
            },
        )
    }
}
