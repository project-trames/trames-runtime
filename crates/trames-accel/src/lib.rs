// SPDX-License-Identifier: GPL-3.0-or-later
#![recursion_limit = "512"]
//! Signed-in, pure accelerators. Disabled calls have no effect and can fall back.
#![no_std]
extern crate alloc;
#[cfg(not(target_os = "none"))]
extern crate std;

mod catalog;
#[cfg(target_os = "none")]
pub use catalog::*;
/// Pinned host C providers. Never advertise them or patch new executable
/// entries on deployments which must execute the original library code.
pub const HOST_LIBRARIES: bool = cfg!(not(target_os = "none"));
#[cfg(not(target_os = "none"))]
pub mod allocator;
pub mod bionic;
pub mod callbacks;
#[cfg(not(target_os = "none"))]
pub mod compute;
pub mod compute_elf;
#[cfg(not(target_os = "none"))]
pub mod glibc;
#[cfg(not(target_os = "none"))]
pub mod integer;
pub mod native;
#[cfg(not(target_os = "none"))]
pub mod numeric;
#[cfg(not(target_os = "none"))]
pub mod streams;
mod strings;
pub use trames_bridge::hash::{Registry, ABI_VERSION, MAX_INPUT};
