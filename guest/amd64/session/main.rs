// SPDX-License-Identifier: GPL-3.0-or-later
//! Trusted amd64 Session boot. No CPL3 mappings or syscall services
//! are supplied by the monitor. The board provides a physical entropy page.
#![recursion_limit = "1024"]
#![no_std]
#![no_main]
extern crate alloc;
use core::arch::global_asm;

#[path = "../../common/entropy.rs"]
mod entropy;

#[unsafe(no_mangle)]
pub fn trames_guest_entropy(bytes: &mut [u8]) -> Result<(), trames_shared::entropy::Unavailable> {
    entropy::fill(trames_kernel::entropy::Supplement::EMPTY, bytes)
}

const DIRECT: u64 = 0xffff_8000_0000_0000;
#[path = "cpu.rs"]
mod arch;
#[path = "../../common/cpu.rs"]
mod cpu;
#[path = "../../common/session.rs"]
mod session;
mod time;
global_asm!(".set boot_cpus, {n}", ".set register_probe, {probe}", include_str!("entry.S"), n = const session::CPUS, probe = const cfg!(session_register_probe) as u8);
