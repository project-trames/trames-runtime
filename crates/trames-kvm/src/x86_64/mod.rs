// SPDX-License-Identifier: GPL-3.0-or-later
//! LP64 amd64 task state; only Linux/amd64 hosts instantiate its KVM executor.
mod cpu;
pub use cpu::{Cpu, Engine};
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub(crate) mod engine;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub(crate) mod features;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub(crate) mod machine;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod space;
