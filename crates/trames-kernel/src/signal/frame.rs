// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use trames_execution::{Aarch64State, SmeConfig, SmeState};

#[cfg(test)]
use super::aarch64::FRAME_SIZE;
pub(super) use super::aarch64::{EXTRA_MAGIC, SVE_MAGIC, TPIDR2_MAGIC, ZA_MAGIC, ZT_MAGIC};
pub type PreparedFrame = super::aarch64::Encoded<std::sync::Mutex<ActionTable>>;
impl PreparedFrame {
    pub fn progress(
        &mut self,
        memory: &mut impl CpuMemory,
    ) -> Result<(), trames_memory::MemoryError> {
        self.copy_out(memory.guest_va_limit(), |address, bytes| {
            memory.write(address, bytes)
        })
    }
    pub(super) fn finish(self) -> super::FrameCommit {
        let (frame, state, clear_sme) = self.into_parts();
        super::FrameCommit {
            frame,
            state,
            clear_sme,
            restored_sme: None,
            returned: false,
        }
    }
}
impl Signals {
    #[allow(clippy::too_many_arguments)]
    pub fn enter_sme_pending(
        &mut self,
        state: &mut Aarch64State,
        memory: &mut impl CpuMemory,
        sig: u32,
        info: Info,
        action: Action,
        sme: Option<(SmeConfig, Option<&SmeState>, bool)>,
    ) -> Result<Option<trames_memory::PageFault>, Errno> {
        self.actions.accept_handler(sig, action);
        self.begin_io();
        let progress = self.io.start_frame(
            self.frame_state(),
            state,
            sig,
            info,
            action,
            sme,
            self.wait_mask,
            memory,
        );
        self.apply_pending_frame(state, progress)
    }
    pub fn enter(
        &mut self,
        state: &mut Aarch64State,
        memory: &mut impl CpuMemory,
        sig: u32,
        info: Info,
        action: Action,
    ) -> Result<(), Errno> {
        self.enter_sme(state, memory, sig, info, action, None)
    }
    pub fn enter_sme(
        &mut self,
        state: &mut Aarch64State,
        memory: &mut impl CpuMemory,
        sig: u32,
        info: Info,
        action: Action,
        sme: Option<(SmeConfig, Option<&SmeState>, bool)>,
    ) -> Result<(), Errno> {
        self.actions.accept_handler(sig, action);
        let mut frame = self.frame_state();
        let rseq = if let Some(mut resume) = self.io.rseq.begin_signal(state.pc) {
            let result = resume.progress(&self.io.rseq, memory);
            state.pc = resume.pc();
            result.map(|_| ()).map_err(|error| match error {
                crate::rseq::ResumeError::Page(_) => Errno(14),
                crate::rseq::ResumeError::Error(error) => error,
            })
        } else {
            Ok(())
        };
        let result = rseq
            .and_then(|()| {
                frame.prepare_sme_restoring(state, sig, info, action, sme, self.wait_mask)
            })
            .and_then(|mut prepared| {
                prepared.progress(memory).map_err(|_| Errno(14))?;
                prepared.commit(&mut frame, state);
                Ok(())
            });
        if let Err(error) = result {
            self.begin_io();
            self.actions.failed_frame(&self.io, sig);
            self.finish_io();
            return Err(error);
        }
        self.wait_mask = None;
        self.commit_frame(frame);
        Ok(())
    }
    pub fn restore(
        &mut self,
        state: &mut Aarch64State,
        memory: &impl CpuMemory,
    ) -> Result<(), Errno> {
        let mut frame = self.frame_state();
        let result = frame.restore(state, memory);
        self.commit_frame(frame);
        result
    }
    pub fn restore_sme(
        &mut self,
        state: &mut Aarch64State,
        memory: &impl CpuMemory,
        config: SmeConfig,
        sme2: bool,
    ) -> Result<Option<Box<SmeState>>, Errno> {
        let mut frame = self.frame_state();
        let result = frame.restore_sme(state, memory, config, sme2);
        self.commit_frame(frame);
        result
    }
}
impl FrameState {
    /// Publish a complete signal frame before changing architectural/task state.
    pub fn enter(
        &mut self,
        state: &mut Aarch64State,
        memory: &mut impl CpuMemory,
        sig: u32,
        info: Info,
        action: Action,
    ) -> Result<(), Errno> {
        self.enter_sme(state, memory, sig, info, action, None)
    }
    pub fn enter_sme(
        &mut self,
        state: &mut Aarch64State,
        memory: &mut impl CpuMemory,
        sig: u32,
        info: Info,
        action: Action,
        sme: Option<(SmeConfig, Option<&SmeState>, bool)>,
    ) -> Result<(), Errno> {
        self.enter_sme_restoring(state, memory, sig, info, action, sme, None)
    }
    #[allow(clippy::too_many_arguments)]
    pub fn enter_sme_restoring(
        &mut self,
        state: &mut Aarch64State,
        memory: &mut impl CpuMemory,
        sig: u32,
        info: Info,
        action: Action,
        sme: Option<(SmeConfig, Option<&SmeState>, bool)>,
        restore_mask: Option<u64>,
    ) -> Result<(), Errno> {
        self.actions.accept_handler(sig, action);
        let mut prepared =
            self.prepare_sme_restoring(state, sig, info, action, sme, restore_mask)?;
        prepared.progress(memory).map_err(|_| Errno(14))?;
        prepared.commit(self, state);
        Ok(())
    }
    pub fn restore_sme(
        &mut self,
        state: &mut Aarch64State,
        memory: &impl CpuMemory,
        config: SmeConfig,
        sme2: bool,
    ) -> Result<Option<Box<SmeState>>, Errno> {
        let address = state.sp;
        Self::restore_scalar(self, state, memory, address)?;
        let registers = self.restore_floating(state, memory, address, Some(config), sme2)?;
        self.restore_stack(state, memory, address)?;
        Ok(registers.flatten())
    }
    pub fn restore(
        &mut self,
        state: &mut Aarch64State,
        memory: &impl CpuMemory,
    ) -> Result<(), Errno> {
        let address = state.sp;
        Self::restore_scalar(self, state, memory, address)?;
        self.restore_floating(state, memory, address, None, false)?;
        self.restore_stack(state, memory, address)
    }
    fn restore_scalar(
        &mut self,
        state: &mut Aarch64State,
        memory: &impl CpuMemory,
        address: u64,
    ) -> Result<(), Errno> {
        super::return_gprs::Gprs::new(address)
            .progress(self, state, None, memory)
            .map_err(|error| match error {
                crate::user_copy::CopyError::Page(_) => Errno(14),
                crate::user_copy::CopyError::Error(error) => error,
            })
    }
    fn restore_floating(
        &mut self,
        state: &mut Aarch64State,
        memory: &impl CpuMemory,
        address: u64,
        config: Option<SmeConfig>,
        sme2: bool,
    ) -> Result<Option<Option<Box<SmeState>>>, Errno> {
        let mut floating = super::return_fp::Floating::new(address, config, sme2, None);
        floating
            .progress(state, memory)
            .map_err(|error| match error {
                crate::user_copy::CopyError::Page(_) => Errno(14),
                crate::user_copy::CopyError::Error(error) => error,
            })?;
        Ok(floating.take_result())
    }
    pub(super) fn restore_stack(
        &mut self,
        state: &Aarch64State,
        memory: &impl CpuMemory,
        address: u64,
    ) -> Result<(), Errno> {
        let saved_alt = AltStack::read(memory, address + 144)?;
        let _ = self.alt_stack.exchange(state.sp, Some(saved_alt));
        self.frames = self.frames.saturating_sub(1);
        Ok(())
    }
}

#[cfg(test)]
mod sme_tests {
    use super::*;
    use trames_memory::{Memory, Permissions};
    fn setup(svcr: u64) -> (Signals, Memory, Aarch64State, SmeState) {
        let mut memory = Memory::default();
        memory.map(0x10000, 0x20000, Permissions::RW).unwrap();
        let state = Aarch64State {
            pc: 0x4000,
            sp: 0x30000,
            tpidr2_el0: 0x713,
            vectors: [0x3713; 32],
            ..Default::default()
        };
        let registers = SmeState {
            svcr,
            z: [0x5a; 2048],
            p: [0x11; 128],
            za: [0xc7; 4096],
            zt: [0xa7; 64],
            ..Default::default()
        };
        (Signals::default(), memory, state, registers)
    }
    fn enter(
        signals: &mut Signals,
        memory: &mut Memory,
        state: &mut Aarch64State,
        registers: &SmeState,
    ) {
        signals
            .enter_sme(
                state,
                memory,
                10,
                Info::default(),
                Action {
                    handler: 0x5000,
                    ..Default::default()
                },
                Some((SmeConfig::default(), Some(registers), true)),
            )
            .unwrap();
    }
    #[test]
    fn live_sme_signal_uses_contiguous_extra_context_and_restores_all_state() {
        let (mut signals, mut memory, mut state, registers) = setup(3);
        let saved = state.clone();
        enter(&mut signals, &mut memory, &mut state, &registers);
        assert_eq!(state.tpidr2_el0, 0);
        assert_eq!(state.pc, 0x5000);
        assert_eq!(
            memory.read_array::<4>(state.sp + 1120).unwrap(),
            EXTRA_MAGIC.to_le_bytes()
        );
        assert_eq!(memory.read_u64(state.sp + 1128).unwrap(), state.sp + 1168);
        let r = signals
            .restore_sme(&mut state, &memory, SmeConfig::default(), true)
            .unwrap()
            .unwrap();
        assert_eq!(state, saved);
        assert_eq!(signals.frames, 0);
        assert_eq!(r.svcr, 3);
        assert_eq!(r.za, registers.za);
        assert_eq!(r.zt, registers.zt);
        assert_eq!(r.p, registers.p);
        for (i, z) in r.z.chunks_exact(64).enumerate() {
            assert_eq!(&z[..16], &saved.vectors[i].to_le_bytes());
            assert_eq!(&z[16..], &[0x5a; 48]);
        }
    }
    #[test]
    fn sme_frame_failure_keeps_prior_native_restore_stages() {
        for bad in 0..3 {
            let (mut signals, mut memory, mut state, registers) = setup(3);
            enter(&mut signals, &mut memory, &mut state, &registers);
            let frame = state.sp;
            match bad {
                0 => memory
                    .write_array(state.sp + 1168 + 16 + 8, 32u16.to_le_bytes())
                    .unwrap(),
                1 => memory
                    .write_array(state.sp + 1128, (state.sp + 1184).to_le_bytes())
                    .unwrap(),
                _ => memory
                    .write_array(state.sp + 1168 + 16 + 2208 + 8, 32u16.to_le_bytes())
                    .unwrap(),
            }
            assert!(signals
                .restore_sme(&mut state, &memory, SmeConfig::default(), true)
                .is_err());
            assert_eq!(state.pc, 0x4000);
            assert_eq!(state.sp, 0x30000);
            assert_ne!(state.sp, frame);
            // Bad SVE metadata and bad EXTRA fail before FPSIMD/TPIDR2;
            // bad ZA VL is checked after both have already committed.
            assert_eq!(state.tpidr2_el0, if bad == 2 { 0x713 } else { 0 });
            assert_eq!(signals.frames, 1);
        }
    }
    #[test]
    fn nonstreaming_sme_signal_keeps_baseline_frame_size_and_nested_tls() {
        let (mut signals, mut memory, mut state, _) = setup(0);
        let saved = state.clone();
        signals
            .enter_sme(
                &mut state,
                &mut memory,
                10,
                Info::default(),
                Action {
                    handler: 0x5000,
                    ..Default::default()
                },
                Some((SmeConfig::default(), None, true)),
            )
            .unwrap();
        assert_eq!(state.sp, saved.sp - FRAME_SIZE as u64);
        assert_eq!(state.tpidr2_el0, 0);
        assert!(signals
            .restore_sme(&mut state, &memory, SmeConfig::default(), true)
            .unwrap()
            .is_none());
        assert_eq!(state, saved);
    }
    #[test]
    fn too_small_altstack_does_not_partially_deliver_sme_signal() {
        let (mut signals, mut memory, mut state, registers) = setup(3);
        let saved = state.clone();
        signals.alt_stack = AltStack {
            sp: 0x10000,
            size: 5000,
            flags: 0,
        };
        assert!(signals
            .enter_sme(
                &mut state,
                &mut memory,
                10,
                Info::default(),
                Action {
                    handler: 0x5000,
                    flags: 0x08000000,
                    ..Default::default()
                },
                Some((SmeConfig::default(), Some(&registers), true))
            )
            .is_err());
        assert_eq!(state, saved);
        assert_eq!(signals.frames, 0);
    }
}
