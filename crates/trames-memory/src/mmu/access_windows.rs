// SPDX-License-Identifier: GPL-3.0-or-later
//! Windows hardware executors use the existing checked host-copy path; no
//! software-CPU alias can enter this optional scalar fast path.
#[inline(always)]
pub(crate) unsafe fn access<const N: usize>(_: bool, _: *mut u8, _: *mut u8) -> bool {
    false
}
