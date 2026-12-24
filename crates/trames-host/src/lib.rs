// SPDX-License-Identifier: GPL-3.0-or-later
//! Portable host protocol adapters. CPU engines and product lifetime stay with callers.
//! Existing host waits and guest byte resources carry all traffic; no service thread.
#![cfg_attr(target_os = "none", no_std)]
extern crate alloc;
#[cfg(not(target_os = "none"))]
pub mod console;
pub mod exec;
#[cfg(not(target_os = "none"))]
pub mod ipc;
pub mod multiplex;
#[cfg(not(target_os = "none"))]
pub mod resident;
#[cfg(not(target_os = "none"))]
pub mod terminal;

// Products link exactly one allocator. The resident image supplies its own
// frame source to the same core and never links the OS mapping adapter.
#[cfg(not(target_os = "none"))]
#[global_allocator]
static OBJECTS: bomalloc::BoGlobalAllocator = bomalloc::BoGlobalAllocator;
#[cfg(target_os = "none")]
pub use bomalloc_core;
