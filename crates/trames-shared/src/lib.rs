// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared execution primitives and optional host resource adapters.
#![no_std]
// Reuse the pinned Rust toolchain's SipHash-1-3 implementation in bare builds.
#![cfg_attr(not(feature = "hosted"), allow(internal_features))]
#![cfg_attr(not(feature = "hosted"), feature(hashmap_internals))]
extern crate alloc;
#[cfg(feature = "hosted")]
extern crate std;

/// Linux kernel identity shared by uname(2), procfs and sysctl.
pub const UTS_RELEASE: &str = "6.0.0-trames";
pub const UTS_VERSION: &str = env!("TRAMES_UTS_VERSION");

/// The allocation-dependent part of the Rust prelude used by kernel
/// modules. Host handles, locks and thread-local state stay explicit.
pub mod prelude {
    pub use alloc::{
        borrow::ToOwned,
        boxed::Box,
        format,
        string::{String, ToString},
        vec,
        vec::Vec,
    };
}
pub mod access;
pub mod collections;
pub mod cpu_set;
pub mod diagnostics;
pub mod display_wire;
#[cfg(feature = "hosted")]
pub use diagnostics::eprintln;
pub mod entropy;
pub mod fault_accounting;
pub mod flows;
pub mod hash;
pub mod intervals;
pub mod io;
pub mod kernel_stack;
pub mod load;
pub mod local;
#[cfg(any(feature = "hosted", test))]
pub use local::thread_local;
mod lock;
pub mod memory;
mod publication;
pub use publication::Published;
pub mod queue;
pub mod registry;
pub mod spin;
pub mod state;
pub mod sync;
mod syscall_dispatch;
pub use lock::Lock;
pub mod time;
mod wake;
pub use wake::{DriverKey, DriverSlot, IoSignal, IoWake, Listeners, WakeQueue};
pub mod allocation;
pub use allocation::{
    read_buffer, SharedBudget, SharedFileAccess, SharedFileAccounting, SharedFileCharge,
    SharedFileContext, MAX_SHARED_BYTES, MAX_SHARED_LENGTH,
};
mod storage;
pub use storage::*;
mod change_source;
mod custody;
pub use change_source::{ChangeListener, ChangeSource};
mod logical_size;
pub use custody::{
    try_or_wait, Admission, Custody, CustodyMember, CustodyRead, CustodyWrite, OwnedRead,
    OwnedWrite,
};
pub use logical_size::{LogicalSize, SizeCycle};
mod file_transaction;
mod readiness;
pub use file_transaction::{FileTransaction, FileTransactionLease, FileTransactionScope};
#[cfg(feature = "hosted")]
pub use readiness::HostSource;
pub use readiness::ReadinessDriver;
pub use readiness::{IoSubscription, Readiness, ResourcePending, ResourceWait};
#[cfg(feature = "hosted")]
mod host_wait;
#[cfg(feature = "hosted")]
pub use host_wait::{HostWait, HostWake};
#[cfg(feature = "hosted")]
pub use host_wait::{HostWait as EmbeddingWait, HostWake as EmbeddingWake};
#[cfg(feature = "hosted")]
pub fn execution_slots() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get())
}
#[cfg(not(feature = "hosted"))]
mod embedding;
#[cfg(not(feature = "hosted"))]
pub use embedding::{
    current_slot, execution_slots, executors, io_pending, service_io, with_embedding, CpuEvents,
    EmbeddingDriver, EmbeddingWait, EmbeddingWake, Executors, IdleReason, Resident,
};
#[cfg(unix)]
#[cfg(feature = "hosted")]
mod peer_close;
#[cfg(unix)]
#[cfg(feature = "hosted")]
pub use peer_close::PeerClose;
#[cfg(windows)]
#[cfg(feature = "hosted")]
pub use trames_platform::PeerClose;
#[cfg(feature = "hosted")]
mod host_events;
#[cfg(feature = "hosted")]
pub use host_events::{HostEvents, HostFd, HostSubscription};
#[cfg(unix)]
#[cfg(feature = "hosted")]
mod pipe;
#[cfg(unix)]
#[cfg(feature = "hosted")]
pub use pipe::NativePipe;
#[cfg(windows)]
#[cfg(feature = "hosted")]
pub use trames_platform::NativePipe;
#[cfg_attr(windows, path = "socket_windows.rs")]
#[cfg(feature = "hosted")]
mod socket;
#[cfg(feature = "hosted")]
pub use socket::NativeSocket;
// Wire batch sizes of the existing Wayland backend. Independent of the
// Linux descriptor limit and the capacity of an AF_UNIX receive queue.
pub const MAX_FDS_OUT: usize = 28;
pub const MAX_BYTES_OUT: usize = 4096;

pub mod boottime;
pub mod monotonic;

mod host_protocol;
pub use host_protocol::Protocols;
#[cfg(feature = "hosted")]
pub use host_protocol::Protocols as HostProtocols;
mod protocol;
#[cfg(feature = "hosted")]
pub use protocol::Protocol as HostProtocol;
pub use protocol::{Protocol, ProtocolEntry, ProtocolInterests, ProtocolSource, ProtocolTurn};
