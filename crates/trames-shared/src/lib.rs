// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared execution primitives and optional host resource adapters.
#![no_std]
// Reuse the pinned Rust toolchain's SipHash-1-3 implementation in bare builds.
#![cfg_attr(not(feature = "hosted"), allow(internal_features))]
#![cfg_attr(not(feature = "hosted"), feature(hashmap_internals))]
extern crate alloc;
#[cfg(feature = "hosted")]
extern crate std;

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
pub mod diagnostics;
#[cfg(feature = "hosted")]
pub use diagnostics::eprintln;
pub mod entropy;
pub mod fault_accounting;
pub mod flows;
pub mod hash;
pub mod intervals;
pub mod io;
pub mod load;
pub mod local;
#[cfg(any(feature = "hosted", test))]
pub use local::thread_local;
mod lock;
pub mod memory;
mod publication;
pub use publication::Published;
pub mod queue;
pub mod spin;
pub mod state;
pub mod sync;
mod syscall_dispatch;
pub use lock::Lock;
pub mod time;
mod wake;
pub use wake::{IoSignal, IoWake, Listeners, WakeQueue};
pub mod allocation;
pub use allocation::{
    read_buffer, SharedBudget, SharedFileAccess, SharedFileAccounting, SharedFileCharge,
    SharedFileContext, MAX_SHARED_BYTES, MAX_SHARED_LENGTH,
};
#[cfg(feature = "hosted")]
mod storage;
#[cfg(feature = "hosted")]
pub use storage::*;
mod custody;
#[cfg(feature = "hosted")]
mod logical_size;
pub use custody::{
    try_or_wait, Admission, Custody, CustodyRead, CustodyWrite, OwnedRead, OwnedWrite,
};
#[cfg(feature = "hosted")]
pub use logical_size::{LogicalSize, SizeCycle};
#[cfg(feature = "hosted")]
mod file_transaction;
mod readiness;
#[cfg(feature = "hosted")]
pub use file_transaction::{FileTransaction, FileTransactionLease, FileTransactionScope};
#[cfg(feature = "hosted")]
pub use readiness::{HostSource, ReadinessDriver};
pub use readiness::{IoSubscription, Readiness, ResourcePending, ResourceWait};
#[cfg(feature = "hosted")]
mod host_wait;
#[cfg(feature = "hosted")]
pub use host_wait::{HostWait, HostWake};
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
pub use socket::{NativeSocket, MAX_BYTES_OUT, MAX_FDS_OUT};

#[cfg(feature = "hosted")]
pub mod boottime;
#[cfg(feature = "hosted")]
pub mod monotonic;

#[cfg(feature = "hosted")]
mod host_protocol;
#[cfg(feature = "hosted")]
pub use host_protocol::HostProtocols;
mod protocol;
#[cfg(feature = "hosted")]
pub use protocol::Protocol as HostProtocol;
pub use protocol::{Protocol, ProtocolEntry, ProtocolInterests, ProtocolSource, ProtocolTurn};
