// SPDX-License-Identifier: GPL-3.0-or-later
//! Register access shared by the ARM execution engine and its optional probe.
use crate::{Error, Result};
use kvm_bindings::*;
use kvm_ioctls::VcpuFd;

pub(super) fn core_register(offset: usize) -> u64 {
    KVM_REG_ARM64 | KVM_REG_SIZE_U64 | KVM_REG_ARM_CORE as u64 | (offset / 4) as u64
}
pub(super) fn system_register(op0: u64, op1: u64, crn: u64, crm: u64, op2: u64) -> u64 {
    KVM_REG_ARM64
        | KVM_REG_SIZE_U64
        | KVM_REG_ARM64_SYSREG as u64
        | op0 << 14
        | op1 << 11
        | crn << 7
        | crm << 3
        | op2
}
pub(super) fn set(cpu: &VcpuFd, id: u64, value: u64) -> Result<()> {
    cpu.set_one_reg(id, &value.to_ne_bytes())
        .map(|_| ())
        .map_err(|e| Error::context(&format!("set KVM register {id:#x}"), e))
}
