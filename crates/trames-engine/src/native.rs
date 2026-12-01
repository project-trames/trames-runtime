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
