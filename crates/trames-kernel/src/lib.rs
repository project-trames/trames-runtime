// SPDX-License-Identifier: GPL-3.0-or-later
//! Execution-independent Linux task state and scheduling policy.
//! Backend transports, decoders and product integration belong to their callers.
#![recursion_limit = "512"]
#![no_std]
extern crate alloc;
#[cfg(feature = "hosted")]
extern crate std;
pub mod barrier;
pub mod clock;
pub mod clone;
pub mod completion;
pub mod entropy;
pub mod execution;
pub use trames_kernel_files as files;
pub use trames_kernel_files::credentials;
pub use trames_kernel_net as net;
pub use trames_memory::regions;
pub use trames_shared::memory::raw;
pub use trames_shared::queue::Backlog;
pub use trames_shared::{
    allocation, collections, diagnostics, eprintln, fault_accounting, flows, hash, intervals, io,
    local, registry, thread_local, time, IoSignal, IoSubscription, IoWake, Listeners, Published,
    Readiness, ResourcePending, ResourceWait, WakeQueue,
};
pub mod futex;
pub mod identity;
pub mod image;
pub mod lifecycle;
pub mod limits;
pub mod parked;
pub mod perf;
pub mod placement;
pub mod power;
pub mod preemption;
pub mod process_vm;
pub mod query;
pub mod rseq;
pub mod scheduling;
pub mod seccomp;
pub mod signal;
pub mod sync;
pub mod syscall_trace;
pub mod system_info;
pub mod task;
pub mod timers;
pub mod usage;
pub mod user_access;
pub mod wake;
pub mod x86_64;

#[cfg(not(feature = "guest-amd64"))]
pub type GuestAbi = trames_execution::Aarch64Abi;
#[cfg(feature = "guest-amd64")]
pub type GuestAbi = trames_execution::X86_64Abi;
pub type GuestState = <GuestAbi as trames_execution::ExecutionArchitecture>::State;
mod user_copy;

// Still transitively dependent on VFS or host synchronization.
#[cfg(feature = "hosted")]
pub mod children;
#[cfg(feature = "hosted")]
pub mod family;

#[cfg(feature = "hosted")]
pub mod task_control;
#[cfg(feature = "hosted")]
pub mod task_parent;
#[cfg(feature = "hosted")]
pub mod vfork;
