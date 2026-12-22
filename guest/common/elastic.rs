// SPDX-License-Identifier: GPL-3.0-or-later
//! Physical backing only. Virtual reservations, page-table translations,
//! pool metadata, budgets and all live pages keep their original lifetime.
use super::{Pool, PAGE};

const BLOCK: usize = 2 << 20;
pub(super) const MIN_PAGES: usize = BLOCK / PAGE;

impl Pool {
    /// Caller still owns the complete retiring extent. The monitor consumes
    /// the range synchronously. It can reject a discard without changing the
    /// allocation contract. Never rely on a returned page being zeroed.
    pub(super) fn discard(&self, start: usize, count: usize, submit: impl FnOnce(usize, usize)) {
        let first = (self.base + start.max(self.prefix) * PAGE).next_multiple_of(BLOCK);
        let end = (self.base + (start + count) * PAGE) & !(BLOCK - 1);
        if first < end {
            submit(first, end - first);
        }
    }
}
