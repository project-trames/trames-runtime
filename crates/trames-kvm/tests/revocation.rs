// SPDX-License-Identifier: GPL-3.0-or-later
#![recursion_limit = "512"]
#![cfg(target_os = "linux")]
#[path = "../../../tests/abi/revocation.rs"]
mod common;
#[test]
#[ignore = "requires real KVM on the matching architecture"]
fn joined_mapping_revocation() {
    #[cfg(target_arch = "x86_64")]
    common::amd64::<trames_kvm::x86_64::Cpu>(&mut Default::default());
    #[cfg(target_arch = "aarch64")]
    common::arm::<trames_kvm::kernel::Cpu>(&mut Default::default());
}

#[cfg(target_arch = "x86_64")]
#[path = "../../../tests/abi/amd64_dirty.rs"]
mod dirty;

#[cfg(target_arch = "x86_64")]
#[test]
#[ignore = "requires amd64 KVM"]
fn shared_dirty_rearm() {
    dirty::run::<trames_kvm::x86_64::Cpu>();
}
