// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux task signal ownership and ABI. Execution engines supply architectural
//! state only at delivery/return boundaries; ordinary execution is untouched.
pub use trames_execution::signal_trampoline_address as trampoline_address;
#[cfg(feature = "hosted")]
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
#[cfg(feature = "hosted")]
mod actions;
#[cfg(feature = "hosted")]
mod control;
#[cfg(feature = "hosted")]
mod control_call;
#[cfg(all(feature = "hosted", test))]
mod control_copy_tests;
#[cfg(feature = "hosted")]
pub use control_call::{ControlCall, ControlCallFor};
#[cfg(feature = "hosted")]
mod fault;
#[cfg(all(feature = "hosted", not(feature = "guest-amd64")))]
mod frame;
#[cfg(all(feature = "hosted", test, not(feature = "guest-amd64")))]
mod frame_failure_tests;
mod handler;
pub use handler::{HandlerEntry, HandlerFrame};
mod frame_slot;
pub use frame_slot::FrameSlot;
mod frame_state;
pub use frame_state::SignalFrame;
pub mod x86_64;
#[cfg(all(feature = "hosted", not(feature = "guest-amd64")))]
pub use frame::PreparedFrame;
#[cfg(feature = "hosted")]
pub use frame_state::FrameState;
#[cfg(all(feature = "hosted", feature = "guest-amd64"))]
pub use x86_64::PreparedFrame;
#[cfg(feature = "hosted")]
mod frame_entry;
mod return_arm;
mod return_fp;
mod return_gprs;
#[cfg(all(feature = "hosted", test, not(feature = "guest-amd64")))]
mod return_tests;
#[cfg(feature = "hosted")]
pub use frame_entry::{FrameCommit, FrameProgress};
#[cfg(all(feature = "hosted", test, not(feature = "guest-amd64")))]
mod frame_copy_tests;
#[cfg(feature = "hosted")]
mod io;
#[cfg(all(feature = "hosted", test))]
mod pid_identity;
#[cfg(feature = "hosted")]
mod reader;
pub use wait::{Wait, WaitOperation, WaitOutput};
#[cfg(feature = "hosted")]
mod wait_call;
#[cfg(all(feature = "hosted", test))]
mod wait_copy_tests;
#[cfg(feature = "hosted")]
pub use actions::Actions;
#[cfg(feature = "hosted")]
pub use io::{
    ExecPeerExit, FdControlCall, Inbox, IoDirectory, IoRoutes, IoTask, SchedulingCall, SendCall,
    TimerTarget,
};
#[cfg(feature = "hosted")]
mod state;
#[cfg(feature = "hosted")]
pub use reader::TaskReader;
#[cfg(feature = "hosted")]
pub use state::{Pending, RetainedInfo, Signals};
#[cfg(feature = "hosted")]
use trames_memory::CpuMemory;
#[cfg(feature = "hosted")]
use trames_vfs::Errno;
#[cfg(feature = "hosted")]
pub use wait::SignalWait;
#[cfg(feature = "hosted")]
pub use wait_call::WaitCall;
