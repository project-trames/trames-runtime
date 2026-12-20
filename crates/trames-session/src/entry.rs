// SPDX-License-Identifier: GPL-3.0-or-later
//! Custody of an accepted CPU exit follows the task, including across a
//! closed session. Moving the whole entry prevents a partial argument import
//! or a policy decision from being left with the previous executor.
use crate::process::seccomp::EntryDecision;
use crate::profile::{PendingSlot, SliceOutcome};
use crate::run_queue::WaitState;

#[derive(Default)]
pub(crate) struct Entry {
    /// Already retired. Only a fresh return from the engine incurs a debit.
    pub outcome: Option<SliceOutcome>,
    pub decision: Option<EntryDecision>,
    pub import: PendingSlot<crate::PendingEntry>,
    /// A group stop requires a new syscall entry, but keeps the old deadline.
    pub restart: Option<WaitState>,
}
