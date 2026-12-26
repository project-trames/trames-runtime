// SPDX-License-Identifier: GPL-3.0-or-later
use super::{Device, Event, Ram};
use crate::{Error, Result};
use kvm_bindings::*;
use kvm_ioctls::{Cap, Kvm, VcpuFd, VmFd};

fn cpuid(kvm: &Kvm, ram: &mut Ram) -> Result<(CpuId, bool)> {
    let supported = kvm
        .get_supported_cpuid(KVM_MAX_CPUID_ENTRIES)
        .map_err(|e| Error::context("CPUID", e))?;
    let leaves = supported.as_slice();
    let basic = leaves
        .iter()
        .find(|l| l.function == 1 && l.index == 0)
        .ok_or_else(|| Error("missing CPUID.1".into()))?;
    let avx = ram.bytes()[0x10ff0..0x10ff8] == 0x5452414d41565831u64.to_le_bytes()
        && basic.ecx & 0x1400_0000 == 0x1400_0000
        && kvm.check_extension(Cap::Xcrs)
        && leaves
            .iter()
            .any(|l| l.function == 13 && l.index == 0 && l.eax & 7 == 7);
    let caps = u64::from(avx)
        | (u64::from(basic.ecx >> 21 & 1) << 1)
        | (u64::from(basic.ecx >> 24 & 1) << 2);
    ram.set_word(110, caps);
    // Only advertise the state saved by the shared session trap frame.
    let mut entries = Vec::with_capacity(leaves.len());
    for mut leaf in leaves.iter().copied() {
        match (leaf.function, leaf.index) {
            (1, 0) if !avx => leaf.ecx &= !0x3c00_1000,
            (7, 0) => {
                let mask = |bits: &[u8]| bits.iter().fold(0u32, |m, i| m | (1 << i));
                leaf.ebx &= !mask(&[14, 16, 17, 21, 26, 27, 28, 30, 31]);
                leaf.ecx &= !mask(&[1, 3, 4, 6, 11, 12, 14]);
                leaf.edx &= !mask(&[2, 3, 8, 22, 23, 24, 25]);
                if !avx {
                    leaf.ebx &= !(1 << 5);
                    leaf.ecx &= !mask(&[9, 10]);
                }
            }
            (7, _) if !avx => continue,
            (7, _) => {
                leaf.eax &= !((1 << 21) | (1 << 22));
                leaf.ebx = 0;
                leaf.ecx = 0;
                leaf.edx = 0;
            }
            (13, _) if !avx || leaf.index > 2 => continue,
            (13, 0) => {
                leaf.eax = 7;
                leaf.ebx = 832;
                leaf.ecx = 832;
                leaf.edx = 0;
            }
            (13, 1) => {
                leaf.eax &= 7;
                leaf.ebx = 832;
                leaf.ecx = 0;
                leaf.edx = 0;
            }
            _ => {}
        }
        entries.push(leaf);
    }
    let id = CpuId::from_entries(&entries).map_err(|e| Error::context("session CPUID", e))?;
    Ok((id, avx))
}

pub(super) fn setup(kvm: &Kvm, vm: &VmFd, count: usize, ram: &mut Ram) -> Result<Vec<VcpuFd>> {
    vm.create_irq_chip()
        .map_err(|e| Error::context("create irqchip", e))?;
    let (id, avx) = cpuid(kvm, ram)?;
    let mut cpus = Vec::with_capacity(count);
    for index in 0..count {
        let fd = vm
            .create_vcpu(index as u64)
            .map_err(|e| Error::context("create vCPU", e))?;
        if index == 0 {
            let khz = fd
                .get_tsc_khz()
                .map_err(|e| Error::context("read TSC", e))?;
            if khz == 0 {
                return Err(Error("KVM returned a zero TSC frequency".into()));
            }
            ram.set_word(11, u64::from(khz) * 1000);
            ram.set_word(12, 1_000_000_000);
        }
        fd.set_cpuid2(&id)
            .map_err(|e| Error::context("set CPUID", e))?;
        let mut s = fd
            .get_sregs()
            .map_err(|e| Error::context("read segments", e))?;
        s.cs = kvm_segment {
            selector: 8,
            type_: 11,
            s: 1,
            present: 1,
            l: 1,
            limit: u32::MAX,
            g: 1,
            ..Default::default()
        };
        let data = kvm_segment {
            selector: 16,
            type_: 3,
            db: 1,
            l: 0,
            ..s.cs
        };
        s.ds = data;
        s.es = data;
        s.fs = data;
        s.gs = data;
        s.ss = data;
        s.cr0 = 0x8001_0033;
        s.cr3 = 0x1000;
        s.cr4 = 0x620 | (u64::from(avx) << 18);
        s.efer = 0xd01;
        fd.set_sregs(&s)
            .map_err(|e| Error::context("set segments", e))?;
        if avx {
            let mut xs = kvm_xcrs {
                nr_xcrs: 1,
                ..Default::default()
            };
            xs.xcrs[0].value = 7;
            fd.set_xcrs(&xs)
                .map_err(|e| Error::context("set XCR0", e))?;
        }
        fd.set_regs(&kvm_regs {
            rip: 0x10000,
            rsp: if index == 0 { 0x100000 } else { 0xd0000 },
            rdi: index as u64,
            rflags: 2,
            ..Default::default()
        })
        .map_err(|e| Error::context("set entry", e))?;
        if index != 0 {
            fd.set_mp_state(kvm_mp_state {
                mp_state: KVM_MP_STATE_RUNNABLE,
            })
            .map_err(|e| Error::context("start secondary vCPU", e))?;
        }
        cpus.push(fd);
    }
    Ok(cpus)
}
pub(super) fn interrupt(vm: &VmFd) -> Result<()> {
    vm.signal_msi(kvm_msi {
        address_lo: 0xfee0_0000,
        data: 66,
        ..Default::default()
    })
    .map_err(|e| Error::context("inject MSI", e))?;
    Ok(())
}
pub(super) fn decode(run: *const kvm_run, size: usize, index: usize, reason: u32) -> Result<Event> {
    if reason != KVM_EXIT_IO {
        return Err(Error(format!("unexpected amd64 KVM exit {reason}")));
    }
    let io = unsafe { (&raw const (*run).__bindgen_anon_1.io).read_volatile() };
    if io.direction != 1
        || io.size != 4
        || io.count != 1
        || io.data_offset > size.saturating_sub(4) as u64
    {
        return Err(Error("invalid OUT layout".into()));
    }
    let value = unsafe {
        run.cast::<u8>()
            .add(io.data_offset as usize)
            .cast::<u32>()
            .read_unaligned()
    };
    match io.port {
        0xf4 if value == (0x4150_0000 | index as u32) => Ok(Event::Offline),
        0xf4 => Ok(Event::Exited(value)),
        0xe0 | 0xe4 => Ok(Event::Device(Device::Network)),
        0xf7 => Ok(Event::Device(Device::Entropy)),
        0xf8 => Ok(Event::Device(Device::Disk)),
        0xf9 => Ok(Event::Device(Device::Console)),
        0xfb => Ok(Event::Device(Device::Release)),
        port => Err(Error(format!("unknown IO port {port:#x}"))),
    }
}
