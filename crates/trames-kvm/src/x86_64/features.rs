// SPDX-License-Identifier: GPL-3.0-or-later
//! One baseline CPUID contract for vCPU creation and the cold host report.
use crate::{Error, Result};
use kvm_bindings::{CpuId, KVM_MAX_CPUID_ENTRIES};
use kvm_ioctls::Kvm;

pub(super) fn baseline(kvm: &Kvm) -> Result<CpuId> {
    let supported = kvm
        .get_supported_cpuid(KVM_MAX_CPUID_ENTRIES)
        .map_err(|e| Error::context("read host CPUID", e))?;
    let mut leaves = Vec::new();
    for function in [0, 1, 0x8000_0000, 0x8000_0001] {
        let mut entry = *supported
            .as_slice()
            .iter()
            .find(|e| e.function == function && e.index == 0)
            .ok_or_else(|| Error("missing baseline CPUID".into()))?;
        entry.flags = 0;
        match function {
            0 => entry.eax = 1,
            1 => {
                entry.ecx = 0;
                entry.edx &= 0x0780_8171;
            }
            0x8000_0000 => entry.eax = 0x8000_0001,
            _ => {
                let required = (1 << 29) | (1 << 20) | (1 << 11);
                if entry.edx & required != required {
                    return Err(Error("KVM lacks long mode/NX/SYSCALL".into()));
                }
                entry.ecx = 0;
                entry.edx = required;
            }
        }
        leaves.push(entry);
    }
    CpuId::from_entries(&leaves).map_err(|e| Error::context("construct baseline CPUID", e))
}

#[cfg(feature = "guest-amd64")]
pub(crate) fn profile(kvm: &Kvm) -> Result<crate::CpuCapabilities> {
    super::machine::require_host()?;
    let leaves = baseline(kvm)?;
    let basic = &leaves.as_slice()[1];
    let mut registers = std::collections::BTreeMap::new();
    for leaf in leaves.as_slice() {
        for (name, value) in [
            ("eax", leaf.eax),
            ("ebx", leaf.ebx),
            ("ecx", leaf.ecx),
            ("edx", leaf.edx),
        ] {
            registers.insert(
                format!("cpuid.{:08x}.{name}", leaf.function),
                u64::from(value),
            );
        }
    }
    let features = [
        (0, "fpu"),
        (4, "tsc"),
        (5, "msr"),
        (6, "pae"),
        (8, "cx8"),
        (15, "cmov"),
        (23, "mmx"),
        (24, "fxsr"),
        (25, "sse"),
        (26, "sse2"),
    ]
    .into_iter()
    .filter_map(|(bit, name)| (basic.edx & (1 << bit) != 0).then_some(name))
    .chain(["syscall", "nx", "lm"])
    .collect::<Vec<_>>()
    .join(" ");
    Ok(crate::CpuCapabilities {
        architecture: "x86_64",
        hwcap: u64::from(basic.edx),
        hwcap2: 0,
        features,
        kvm_capabilities: [
            kvm_ioctls::Cap::UserMemory,
            kvm_ioctls::Cap::ImmediateExit,
            kvm_ioctls::Cap::Xsave,
            kvm_ioctls::Cap::VcpuEvents,
            kvm_ioctls::Cap::SetTssAddr,
            kvm_ioctls::Cap::SetIdentityMapAddr,
        ]
        .into_iter()
        .map(|cap| (format!("{cap:?}"), kvm.check_extension(cap)))
        .collect(),
        registers,
    })
}
