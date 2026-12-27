// SPDX-License-Identifier: GPL-3.0-or-later
//! The resident kernel owns the Linux ABI, process handles and copyout.
//! The monitor owns native objects. The private device lane carries only
//! retained capability IDs, fixed-width scalars, and captured inline data.
use alloc::{sync::Arc, vec::Vec};
#[cfg(any(test, target_os = "none"))]
use trames_memory::SharedMapping;
use trames_platform::dxg::{abi::Operation, *};

type Args = [u64; 16];
const HELLO: u64 = 0;
const VERSION: u32 = 0x44584701;
const RELEASE: u64 = 1;
const ENUM: u64 = 2;
const OPEN: u64 = 3;
const QUERY: u64 = 4;
const FEATURE: u64 = 5;
const DEVICE: u64 = 6;
const CONTEXT: u64 = 7;
const PAGING: u64 = 8;
const SYNC: u64 = 9;
const ESCAPE: u64 = 10;
const CONTROL: u64 = 11;
const BIND: u64 = 12;
const RESERVE: u64 = 13;
const MAP: u64 = 14;
const FREE: u64 = 15;
const ALLOCATE: u64 = 16;
const RESIDENT: u64 = 17;
const QUEUE: u64 = 18;
const COMMAND: u64 = 19;
const WAIT: u64 = 20;
const FENCE_SYNC: u64 = 21;

#[cfg(any(test, target_os = "none"))]
#[path = "dxg_wire_guest.rs"]
mod guest;
#[cfg(target_os = "none")]
pub(super) use guest::pin;
#[cfg(any(test, target_os = "none"))]
pub use guest::{connect, Link};

#[cfg(not(target_os = "none"))]
#[path = "dxg_wire_host.rs"]
mod host;
#[cfg(not(target_os = "none"))]
pub use host::{Aperture, Server};
