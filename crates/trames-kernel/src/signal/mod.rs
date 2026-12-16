// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux task signal ownership and ABI. Execution engines supply architectural
//! state only at delivery/return boundaries; ordinary execution is untouched.
pub use trames_execution::signal_trampoline_address as trampoline_address;
#[cfg(feature = "tasks")]
use trames_shared::prelude::*;
pub mod aarch64;
mod alt_stack;
mod boundary;
pub use boundary::{Boundary, DeviceWait};
mod context;
mod control_operation;
pub use context::IoContext;
pub use control_operation::{ControlOperation, Controls};
mod info;
mod interrupted;
pub use interrupted::{Interrupted, IoWait};
mod mailbox;
pub use mailbox::Mailbox;
mod pending;
mod policy;
#[cfg(test)]
mod policy_tests;
mod selection;
pub mod send;
mod sighand;
pub use sighand::Sighand;
mod wait;
pub use alt_stack::{AltStack, StackSpace, SS_AUTODISARM, SS_DISABLE};
pub use info::{write_siginfo, write_signalfd, Info};
pub use pending::{Delivery, PendingQueue};
pub use policy::{
    disposition, ignored, Action, ActionTable, Disposition, Fault, MaskInput, UNBLOCKABLE,
};
pub use selection::group_transition;
pub use selection::{discard_opposing, DeliverySource};
#[cfg(feature = "tasks")]
mod actions;
#[cfg(feature = "tasks")]
mod control;
#[cfg(feature = "tasks")]
mod control_call;
#[cfg(all(feature = "hosted", test))]
mod control_copy_tests;
#[cfg(feature = "tasks")]
pub use control_call::{ControlCall, ControlCallFor};
#[cfg(feature = "tasks")]
mod fault;
#[cfg(all(feature = "tasks", not(feature = "guest-amd64")))]
mod frame;
#[cfg(all(feature = "tasks", test, not(feature = "guest-amd64")))]
mod frame_failure_tests;
mod handler;
pub use handler::{HandlerEntry, HandlerFrame};
mod frame_slot;
pub use frame_slot::FrameSlot;
mod frame_state;
pub use frame_state::SignalFrame;
pub mod x86_64;
#[cfg(all(feature = "tasks", not(feature = "guest-amd64")))]
pub use frame::PreparedFrame;
#[cfg(feature = "tasks")]
pub use frame_state::FrameState;
#[cfg(all(feature = "tasks", feature = "guest-amd64"))]
pub use x86_64::PreparedFrame;
#[cfg(feature = "tasks")]
mod frame_entry;
mod return_arm;
mod return_fp;
mod return_gprs;
#[cfg(all(feature = "tasks", test, not(feature = "guest-amd64")))]
mod return_tests;
#[cfg(feature = "tasks")]
pub use frame_entry::{FrameCommit, FrameProgress};
#[cfg(all(feature = "tasks", test, not(feature = "guest-amd64")))]
mod frame_copy_tests;
#[cfg(feature = "tasks")]
mod io;
#[cfg(all(feature = "hosted", test))]
mod pid_identity;
#[cfg(feature = "tasks")]
mod reader;
pub use wait::{Wait, WaitOperation, WaitOutput};
#[cfg(feature = "tasks")]
mod wait_call;
#[cfg(all(feature = "hosted", test))]
mod wait_copy_tests;
#[cfg(feature = "tasks")]
pub use actions::Actions;
#[cfg(feature = "tasks")]
pub use io::{
    ExecPeerExit, FdControlCall, Inbox, IoDirectory, IoRoutes, IoTask, SchedulingCall, SendCall,
    TimerTarget,
};
#[cfg(feature = "tasks")]
mod state;
#[cfg(feature = "tasks")]
pub use reader::TaskReader;
#[cfg(feature = "tasks")]
pub use state::{Pending, RetainedInfo, Signals};
#[cfg(feature = "tasks")]
use trames_memory::CpuMemory;
#[cfg(feature = "tasks")]
use trames_vfs::Errno;
#[cfg(feature = "tasks")]
pub use wait::SignalWait;
#[cfg(feature = "tasks")]
pub use wait_call::WaitCall;
