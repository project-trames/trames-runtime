// SPDX-License-Identifier: GPL-3.0-or-later
#![recursion_limit = "512"]
//! Signed-in, pure accelerators. Disabled calls have no effect and can fall back.
pub mod allocator;
pub mod bionic;
pub mod callbacks;
pub mod compute;
pub mod compute_elf;
pub mod glibc;
pub mod integer;
pub mod native;
pub mod numeric;
pub mod streams;
mod strings;
pub use trames_bridge::hash::{Registry, ABI_VERSION, MAX_INPUT};
