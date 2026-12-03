// SPDX-License-Identifier: GPL-3.0-or-later
//! Bounded, one-vCPU transport experiment. No production backend or interpreter.
//! Build on the development host; run with an external cgroup and timeout.
#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
fn main() {
    eprintln!("this hardware experiment requires Linux/x86_64");
    std::process::exit(2);
}
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn main() {
    if let Err(error) = transport::smoke() {
        eprintln!("amd64 KVM smoke failed: {error}");
        std::process::exit(1);
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[path = "amd64_kvm/transport.rs"]
pub mod transport;
