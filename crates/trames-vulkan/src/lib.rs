// SPDX-License-Identifier: GPL-3.0-or-later
#![no_std]
#![recursion_limit = "512"]
//! Experimental Vulkan compute, graphics and native display over an independent NativeCall.
extern crate alloc;
#[cfg(not(target_os = "none"))]
#[macro_use]
extern crate std;
pub const PROFILE: u64 = 0x0001_0006;
pub const AUXV_KEY: u64 = 0x5452_0008;
#[cfg(not(target_os = "none"))]
mod acceleration;
#[cfg(not(target_os = "none"))]
mod backend;
mod protocol;
pub use protocol::{Invocation, TransferMetrics};
#[cfg(any(test, target_os = "none"))]
#[cfg_attr(
    test,
    expect(
        dead_code,
        reason = "Hosted tests drive Guest jobs without the Guest display and recording entry points"
    )
)]
mod resident;
#[cfg(windows)]
pub use backend::enable_video_interop;
pub use backend::Backend;
#[cfg(target_os = "none")]
pub use backend::{
    Device, Display, DisplaySession, Graph, Job, Recording, Request, Submission, SurfaceLease,
};
#[cfg(target_os = "none")]
use resident as backend;
#[cfg(not(target_os = "none"))]
pub type DisplaySession = trames_wayland::Server;
mod context;
pub use context::{Context, PreparedCall, RecordingAdmission, WeakContext};
mod budget;
#[cfg(not(target_os = "none"))]
mod display;
#[cfg(not(target_os = "none"))]
mod task;
pub use budget::Budget;
#[cfg(target_os = "none")]
pub use budget::Charge;
#[cfg(not(target_os = "none"))]
pub use display::Display;

/// A GPU job may await both producer completion and its original image pool.
pub type JobSubscription = (
    trames_shared::IoSubscription,
    Option<trames_shared::IoSubscription>,
);

#[cfg(any(test, target_os = "none"))]
mod buffers;
#[cfg(any(test, target_os = "none"))]
pub use buffers::Buffers;
pub mod transport;
