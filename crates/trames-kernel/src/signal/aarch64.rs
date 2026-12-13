// SPDX-License-Identifier: GPL-3.0-or-later
//! AArch64 signal entry. Build one final buffer and retain the byte
//! cursor across page waits. Architectural changes commit after copyout.
pub use super::return_arm::Restore;
pub use super::return_fp::VectorRestore;
pub use super::return_gprs::Gprs;
use super::*;
use crate::{
    files::Errno,
    sync::Lock,
    user_access::{InputError, PAGE_SIZE},
};
use alloc::{vec, vec::Vec};
use trames_execution::{Aarch64State, Registers, SmeConfig, SmeState};

pub const FRAME_SIZE: usize = 4688;
/// A frame is serialized once, then copied page by page on the original task.
/// Its architectural changes commit only after copyout.
pub struct Encoded<L> {
    frame: SignalFrame<L>,
    state: Aarch64State,
    address: u64,
    bytes: Vec<u8>,
    copied: usize,
    default_restorer: bool,
    pub clear_sme: bool,
}

impl<L> Encoded<L> {
    pub fn address(&self) -> u64 {
        self.address
    }
    pub fn copy_out<E: InputError>(
        &mut self,
        limit: u64,
        mut store: impl FnMut(u64, &[u8]) -> Result<(), E>,
    ) -> Result<(), E> {
        if self.default_restorer {
            self.state.set_x(30, super::trampoline_address(limit));
        }
        while self.copied < self.bytes.len() {
            let address = self
                .address
                .checked_add(self.copied as u64)
                .ok_or(E::invalid())?;
            let count =
                (self.bytes.len() - self.copied).min((PAGE_SIZE - address % PAGE_SIZE) as usize);
            store(address, &self.bytes[self.copied..self.copied + count])?;
            self.copied += count;
        }
        Ok(())
    }
    pub fn interrupted_pc(&mut self, pc: u64) {
        debug_assert_eq!(self.copied, 0);
        self.bytes[568..576].copy_from_slice(&pc.to_le_bytes());
    }

    pub fn commit(self, frame: &mut SignalFrame<L>, state: &mut Aarch64State) {
        let (next, regs, _) = self.into_parts();
        *frame = next;
        *state = regs;
    }
    pub fn into_parts(self) -> (SignalFrame<L>, Aarch64State, bool) {
        assert_eq!(
            self.copied,
            self.bytes.len(),
            "complete original signal frame"
        );
        (self.frame, self.state, self.clear_sme)
    }
}
impl<L: Lock<ActionTable>> SignalFrame<L> {
    #[allow(clippy::too_many_arguments)]
    pub fn prepare_sme_restoring(
        &self,
        state: &Aarch64State,
        sig: u32,
        info: Info,
        action: Action,
        sme: Option<(SmeConfig, Option<&SmeState>, bool)>,
        restore_mask: Option<u64>,
    ) -> Result<Encoded<L>, Errno> {
        let mut state = state.clone();
        let mut next = SignalFrame {
            actions: self.actions.shared(),
            mask: self.mask,
            frames: self.frames,
            alt_stack: self.alt_stack,
        };
        let records = sme.map(Layout::new).transpose()?;
        let extra = records
            .as_ref()
            .is_some_and(|r| 1120 + r.len() > FRAME_SIZE);
        let start = if extra { 1168 } else { 1120 };
        let size = records
            .as_ref()
            .map_or(FRAME_SIZE, |r| FRAME_SIZE.max(start + r.len()));
        if !(1..=64).contains(&sig) {
            return Err(Errno(14));
        }
        let old_alt = self.alt_stack;
        let stack = old_alt.frame(state.sp, action, 0).ok_or(Errno(14))?;
        let top = stack.top;
        let sp = top.checked_sub(size as u64).ok_or(Errno(14))? & !15;
        if sp < stack.floor {
            return Err(Errno(14));
        }
        let mut frame = vec![0; size];
        write_siginfo(&mut frame[..128], sig, info);
        frame[144..152].copy_from_slice(&old_alt.sp.to_le_bytes());
        frame[152..156].copy_from_slice(&old_alt.reported_flags(state.sp).to_le_bytes());
        frame[160..168].copy_from_slice(&old_alt.size.to_le_bytes());
        frame[168..176].copy_from_slice(&restore_mask.unwrap_or(self.mask).to_le_bytes());
        frame[304..312].copy_from_slice(&info.fault.unwrap_or(0).to_le_bytes());
        for r in 0..31 {
            frame[312 + r * 8..320 + r * 8].copy_from_slice(&state.x(r).to_le_bytes());
        }
        frame[560..568].copy_from_slice(&state.sp.to_le_bytes());
        frame[568..576].copy_from_slice(&state.pc.to_le_bytes());
        frame[576..584].copy_from_slice(&(state.nzcv as u64).to_le_bytes());
        frame[592..596].copy_from_slice(&0x46508001u32.to_le_bytes());
        frame[596..600].copy_from_slice(&528u32.to_le_bytes());
        frame[600..604].copy_from_slice(&state.fpsr.to_le_bytes());
        frame[604..608].copy_from_slice(&state.fpcr.to_le_bytes());
        for r in 0..32 {
            frame[608 + r * 16..624 + r * 16].copy_from_slice(&state.vectors[r].to_le_bytes());
        }
        if let Some(records) = records {
            if extra {
                header(&mut frame[1120..], EXTRA_MAGIC, 32);
                frame[1128..1136].copy_from_slice(&(sp + start as u64).to_le_bytes());
                frame[1136..1140].copy_from_slice(&(records.len() as u32).to_le_bytes());
            }
            records.write(&mut frame[start..start + records.len()], state.tpidr2_el0);
        }
        if sme.is_some() {
            state.tpidr2_el0 = 0;
        }
        next.alt_stack = stack.entered;
        next.mask = action.handler_mask(sig, next.mask);
        state.set_x(0, sig as u64);
        state.set_x(1, sp);
        state.set_x(2, sp + 128);
        state.set_x(
            30,
            if action.flags & 0x04000000 == 0 {
                0x7fff_ffd0_0000
            } else {
                action.restorer
            },
        );
        state.sp = sp;
        state.pc = action.handler;
        next.frames = next.frames.saturating_add(1);
        Ok(Encoded {
            frame: next,
            state,
            address: sp,
            bytes: frame,
            copied: 0,
            default_restorer: action.flags & 0x04000000 == 0,
            clear_sme: sme.is_some(),
        })
    }
}
pub(super) const SVE_MAGIC: u32 = 0x53564501;
pub(super) const ZA_MAGIC: u32 = 0x54366345;
pub(super) const ZT_MAGIC: u32 = 0x5a544e01;
pub(super) const TPIDR2_MAGIC: u32 = 0x54504902;
pub(super) const EXTRA_MAGIC: u32 = 0x45585401;
fn aligned(n: usize) -> usize {
    (n + 15) & !15
}
fn header(out: &mut [u8], magic: u32, size: usize) {
    out[..4].copy_from_slice(&magic.to_le_bytes());
    out[4..8].copy_from_slice(&(size as u32).to_le_bytes());
}
/// Size the optional records before choosing the user stack. Write them
/// directly into the already zeroed frame, including all ABI padding.
struct Layout<'a> {
    config: SmeConfig,
    streaming: Option<&'a SmeState>,
    active: Option<&'a SmeState>,
    sve: usize,
    za: usize,
    zt: usize,
}
impl<'a> Layout<'a> {
    fn new(
        (config, registers, sme2): (SmeConfig, Option<&'a SmeState>, bool),
    ) -> Result<Self, Errno> {
        let vl = config.vl as usize;
        if !matches!(vl, 16 | 32 | 64) {
            return Err(Errno(14));
        }
        let streaming = registers.filter(|r| r.svcr & 1 != 0);
        let active = registers.filter(|r| r.svcr & 2 != 0);
        let sve = streaming.map_or(0, |_| aligned(16 + vl * 32 + vl / 8 * 17));
        let za = 16 + active.map_or(0, |_| vl * vl);
        let zt = if sme2 && active.is_some() { 80 } else { 0 };
        Ok(Self {
            config,
            streaming,
            active,
            sve,
            za,
            zt,
        })
    }
    fn len(&self) -> usize {
        16 + self.sve + self.za + self.zt + 16
    }
    fn write(&self, out: &mut [u8], tpidr2: u64) {
        debug_assert_eq!(out.len(), self.len());
        let vl = self.config.vl as usize;
        header(out, TPIDR2_MAGIC, 16);
        out[8..16].copy_from_slice(&tpidr2.to_le_bytes());
        let (sve, rest) = out[16..].split_at_mut(self.sve);
        if let Some(r) = self.streaming {
            header(sve, SVE_MAGIC, self.sve);
            let n = vl * 32;
            let predicates = vl / 8 * 16;
            sve[8..10].copy_from_slice(&self.config.vl.to_le_bytes());
            sve[10..12].copy_from_slice(&1u16.to_le_bytes());
            sve[16..16 + n].copy_from_slice(&r.z[..n]);
            sve[16 + n..16 + n + predicates].copy_from_slice(&r.p[..predicates]);
            // Streaming FFR is unavailable without FA64 and remains zero.
        }
        let (za, rest) = rest.split_at_mut(self.za);
        header(za, ZA_MAGIC, self.za);
        za[8..10].copy_from_slice(&self.config.vl.to_le_bytes());
        if let Some(r) = self.active {
            za[16..].copy_from_slice(&r.za[..vl * vl]);
            if self.zt != 0 {
                header(rest, ZT_MAGIC, self.zt);
                rest[8..10].copy_from_slice(&1u16.to_le_bytes());
                rest[16..80].copy_from_slice(&r.zt);
            }
        }
    }
}
