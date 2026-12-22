// SPDX-License-Identifier: GPL-3.0-or-later
//! Cold native effects inside an engine-owned execution entry.
#[derive(Clone, Copy, Debug)]
pub struct NativeCall {
    pub pc: u64,
    pub module: u64,
    pub function: u64,
    pub args: [u64; 3],
}
pub struct NativeReturn {
    pub value: u64,
    pub fallback: bool,
    /// Finish retiring this call, then let this same task review pending
    /// control, time or memory events before running more guest instructions.
    pub review: bool,
}
/// # Safety
/// `read_only` may return true only when invocation cannot write guest bytes,
/// change mappings/permissions/storage, call guest code or release its frozen
/// memory ownership. Engines may retain qualified raw CPU loans across it.
/// `None` preserves the pending HLT: effects must be absent, or captured in the
/// caller's original asynchronous continuation for exactly-once resumption.
pub unsafe trait NativeHandler<M> {
    fn enabled(&self) -> bool {
        true
    }
    fn read_only(&self, _call: NativeCall) -> bool {
        false
    }
    fn invoke(&mut self, memory: &mut M, call: NativeCall) -> Option<NativeReturn>;
}
pub struct DeferredNative;
// SAFETY: no effects or retained pointers.
unsafe impl<M> NativeHandler<M> for DeferredNative {
    fn enabled(&self) -> bool {
        false
    }
    fn invoke(&mut self, _: &mut M, _: NativeCall) -> Option<NativeReturn> {
        None
    }
}

/// Only the UD2 itself has been executed. An inaccessible marker tail must
/// not replace #UD with a data fault. A transient byte lease must instead
/// suspend the original instruction, before any device effect.
pub fn x86_64_media_slot(
    pc: u64,
    fetch: impl FnMut(u64) -> Result<u32, trames_memory::MemoryError>,
) -> Result<bool, trames_memory::MemoryError> {
    use trames_execution::x86_64_native::{matches_bytes, INSTRUCTION};
    match matches_bytes(pc, &INSTRUCTION.to_le_bytes(), fetch) {
        Err(error @ trames_memory::MemoryError::Pending(_)) => Err(error),
        Err(_) => Ok(false),
        matched => matched,
    }
}

/// Hosted amd64 backends have already imported the hardware exception.
/// Retain it only if this is a real #UD. The Guest checks the slot before
/// importing the hardware trap and already has the original logical state.
pub fn x86_64_media_trap(
    state: &mut trames_execution::X86_64UserState,
    logical: (u64, u64, u64, u64),
    media: trames_execution::x86_64_native::MediaCalls,
    fetch: impl FnMut(u64) -> Result<u32, trames_memory::MemoryError>,
) -> Result<
    Option<super::SliceOutcome<trames_execution::X86_64Abi>>,
    super::CpuFault<trames_execution::X86_64Abi>,
> {
    if state.trap != 6 || !media.accepts(&state.regs) {
        return Ok(None);
    }
    let pc = state.regs.rip;
    let matched = x86_64_media_slot(pc, fetch);
    if matches!(matched, Ok(false)) {
        return Ok(None);
    }
    (
        state.trap,
        state.error_code,
        state.fault_address,
        state.orig_rax,
    ) = logical;
    matched.map_err(|error| super::CpuFault::Memory { pc, error })?;
    Ok(Some(super::SliceOutcome::NativeCall {
        instructions: 0,
        pc,
        module: state.regs.r10,
        function: state.regs.r11,
    }))
}
