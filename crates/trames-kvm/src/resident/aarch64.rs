// SPDX-License-Identifier: GPL-3.0-or-later
use super::{Device, Event, Ram};
use crate::{Error, Result};
use kvm_bindings::*;
use kvm_ioctls::{Kvm, VcpuFd, VmFd};
use std::mem::offset_of;

pub(super) fn setup(_: &Kvm, vm: &VmFd, count: usize, _: &mut Ram) -> Result<Vec<VcpuFd>> {
    let mut init = kvm_vcpu_init::default();
    vm.get_preferred_target(&mut init)
        .map_err(|e| Error::context("preferred CPU", e))?;
    let mut cpus = Vec::with_capacity(count);
    for index in 0..count {
        let fd = vm
            .create_vcpu(index as u64)
            .map_err(|e| Error::context("create vCPU", e))?;
        fd.vcpu_init(&init)
            .map_err(|e| Error::context("init vCPU", e))?;
        for (offset, value) in [
            (offset_of!(kvm_regs, regs.pc), 0x10000u64),
            (offset_of!(kvm_regs, regs.pstate), 0x3c5),
            (offset_of!(kvm_regs, regs.regs), index as u64),
        ] {
            let id = KVM_REG_ARM64
                | KVM_REG_SIZE_U64
                | u64::from(KVM_REG_ARM_CORE)
                | (offset / 4) as u64;
            fd.set_one_reg(id, &value.to_ne_bytes())
                .map_err(|e| Error::context("set entry register", e))?;
        }
        cpus.push(fd);
    }
    let gic = vm
        .create_device(&mut kvm_create_device {
            type_: kvm_device_type_KVM_DEV_TYPE_ARM_VGIC_V3,
            ..Default::default()
        })
        .map_err(|e| Error::context("create VGICv3", e))?;
    for (kind, base) in [
        (KVM_VGIC_V3_ADDR_TYPE_DIST, 0xc800_0000u64),
        (KVM_VGIC_V3_ADDR_TYPE_REDIST, 0xca00_0000),
    ] {
        gic.set_device_attr(&kvm_device_attr {
            group: KVM_DEV_ARM_VGIC_GRP_ADDR,
            attr: u64::from(kind),
            addr: (&raw const base) as u64,
            flags: 0,
        })
        .map_err(|e| Error::context("VGIC address", e))?;
    }
    gic.set_device_attr(&kvm_device_attr {
        group: KVM_DEV_ARM_VGIC_GRP_CTRL,
        attr: u64::from(KVM_DEV_ARM_VGIC_CTRL_INIT),
        addr: 0,
        flags: 0,
    })
    .map_err(|e| Error::context("init VGIC", e))?;
    Ok(cpus)
}
pub(super) fn interrupt(vm: &VmFd) -> Result<()> {
    let irq = (KVM_ARM_IRQ_TYPE_SPI << KVM_ARM_IRQ_TYPE_SHIFT) | 32;
    for active in [true, false] {
        vm.set_irq_line(irq, active)
            .map_err(|e| Error::context("inject SPI", e))?;
    }
    Ok(())
}
pub(super) fn decode(run: *const kvm_run, _: usize, _: usize, reason: u32) -> Result<Event> {
    if reason != KVM_EXIT_MMIO {
        return Err(Error(format!("unexpected arm KVM exit {reason}")));
    }
    let io = unsafe { (&raw const (*run).__bindgen_anon_1.mmio).read_volatile() };
    if io.is_write != 1 || io.len != 4 {
        return Err(Error("invalid MMIO layout".into()));
    }
    let value = u32::from_le_bytes(io.data[..4].try_into().unwrap());
    match io.phys_addr {
        0xd000_0000 => Ok(Event::Exited(value)),
        0xd000_0008 => Ok(Event::Offline),
        0xd000_0030 => Ok(Event::Device(Device::Entropy)),
        0xd000_0100 | 0xd000_0104 => Ok(Event::Device(Device::Network)),
        0xd000_0108 => Ok(Event::Device(Device::Disk)),
        0xd000_010c => Ok(Event::Device(Device::Console)),
        0xd000_0114 => Ok(Event::Device(Device::Release)),
        address => Err(Error(format!("unknown MMIO write {address:#x}"))),
    }
}
