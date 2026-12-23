// SPDX-License-Identifier: GPL-3.0-or-later
#![recursion_limit = "512"]
#[path = "../../../tests/abi/revocation.rs"]
mod common;
#[test]
fn joined_mapping_revocation() {
    common::arm::<trames_interpreter::Cpu>(&mut Default::default());
}
#[test]
fn native_mapping_revocation() {
    common::native::<trames_interpreter::Cpu>();
}
