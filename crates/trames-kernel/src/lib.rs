// SPDX-License-Identifier: GPL-3.0-or-later
//! Execution-independent Linux task state and scheduling policy.
//! Backend transports, decoders and product integration belong to their callers.
#![cfg_attr(not(feature = "hosted"), no_std)]
#![recursion_limit = "512"]
extern crate alloc;
pub mod clock;
pub use trames_kernel_files as files;
pub use trames_kernel_files::credentials;
pub mod futex;
pub mod identity;
pub mod lifecycle;
pub mod placement;
pub mod preemption;
pub mod scheduling;
pub mod signal;
pub mod sync;
pub mod timers;

#[cfg(not(feature = "guest-amd64"))]
pub type GuestAbi = trames_execution::Aarch64Abi;
#[cfg(feature = "guest-amd64")]
pub type GuestAbi = trames_execution::X86_64Abi;
pub type GuestState = <GuestAbi as trames_execution::ExecutionArchitecture>::State;
// Still transitively dependent on VFS, Memory or host synchronization.
#[cfg(feature = "hosted")]
pub mod children;
#[cfg(feature = "hosted")]
pub mod clone;
#[cfg(feature = "hosted")]
pub mod completion;
#[cfg(feature = "hosted")]
pub mod family;
#[cfg(feature = "hosted")]
pub mod limits;
#[cfg(feature = "hosted")]
pub mod perf;
#[cfg(feature = "hosted")]
pub mod power;
#[cfg(feature = "hosted")]
pub mod query;
#[cfg(feature = "hosted")]
pub mod rseq;
#[cfg(feature = "hosted")]
pub mod task;
#[cfg(feature = "hosted")]
pub mod task_control;
#[cfg(feature = "hosted")]
pub mod task_parent;
#[cfg(feature = "hosted")]
pub mod usage;
#[cfg(feature = "hosted")]
mod user_copy;
#[cfg(feature = "hosted")]
pub mod vfork;
#[cfg(feature = "hosted")]
pub mod x86_64;
