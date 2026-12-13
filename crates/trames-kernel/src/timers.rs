// SPDX-License-Identifier: GPL-3.0-or-later
//! POSIX and interval timers. Each index uses elapsed time on exactly one
//! clock. The embedding supplies clock samples, object locks and wake targets.
mod abi;
mod index;
mod intervals;
mod registry;
mod sleep;
mod state;
pub use abi::{timer_call, Event, Import, Input, Times, ALARM};
pub use index::DeadlineQueue;
pub use intervals::CpuIntervals;
pub use registry::Registry;
pub use sleep::CpuWait;
pub use state::{Arm, State};
#[cfg(test)]
mod tests;

#[cfg(feature = "hosted")]
mod hosted;
#[cfg(feature = "hosted")]
pub(crate) use hosted::CpuSchedule;
#[cfg(feature = "hosted")]
pub use hosted::{Call, CpuSleep, TimerWake, Timers};
