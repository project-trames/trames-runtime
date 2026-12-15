// SPDX-License-Identifier: GPL-3.0-or-later
//! Hosted time and physical interrupt handles for the shared scheduling policy.
pub(super) type Slots = trames_kernel::preemption::Slots<
    trames_shared::time::Instant,
    alloc::sync::Arc<dyn trames_engine::ExecutionInterrupt>,
>;
