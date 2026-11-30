// SPDX-License-Identifier: GPL-3.0-or-later
//! Manual benchmark ownership for the exact production fault-window registry.
use super::*;
pub(crate) struct Windows(Vec<host::CpuMapping>);
impl Windows {
    pub(crate) fn new(count: usize) -> Option<Self> {
        (0..count)
            .map(|_| host::CpuMapping::new())
            .collect::<Option<Vec<_>>>()
            .map(Self)
    }
    pub(crate) fn last(&self) -> usize {
        self.0.last().expect("nonempty windows").cpu.as_ptr() as usize
    }
    pub(crate) fn contains(address: usize) -> bool {
        fault::contains(address)
    }
}
