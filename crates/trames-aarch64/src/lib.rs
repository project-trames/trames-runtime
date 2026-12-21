// SPDX-License-Identifier: GPL-3.0-or-later
// Check Send and Sync through the shared root's physical write grants,
// including the original charge and budget graph, as in trames-memory.
#![recursion_limit = "512"]
//! Shared AArch64 MMU tables; CPU transports and Linux policy stay separate.
pub mod shared_tables;
pub mod space;
