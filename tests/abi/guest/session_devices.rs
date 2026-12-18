// SPDX-License-Identifier: GPL-3.0-or-later
//! Link both existing monitor adapters with one Rust runtime.
#[path = "../../../crates/trames-vfs/examples/session_disk.rs"]
mod disk;
#[path = "../../../crates/trames-vulkan/examples/session_gpu.rs"]
mod gpu;
