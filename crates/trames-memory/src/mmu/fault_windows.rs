// SPDX-License-Identifier: GPL-3.0-or-later
//! There are no software-CPU recovery ranges in the WHPX composition. Guest
//! exceptions are handled by the shared guest monitor, not a host SEH handler.
#[cfg(feature = "native-code")]
pub(crate) struct NativeDataRange;
#[cfg(feature = "native-code")]
impl NativeDataRange {
    pub(crate) fn new(_: usize, _: usize) -> Option<Self> {
        None
    }
}
