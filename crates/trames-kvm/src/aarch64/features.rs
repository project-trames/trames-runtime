// SPDX-License-Identifier: GPL-3.0-or-later
//! Cold vCPU feature discovery. Never infer guest features from host auxv.
#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
mod native {
    use super::super::registers::system_register;
    use crate::{CpuCapabilities, Error, Result};
    use kvm_bindings::{
        kvm_vcpu_init, KVM_CAP_ARM_MTE, KVM_CAP_ARM_PTRAUTH_ADDRESS, KVM_CAP_ARM_PTRAUTH_GENERIC,
        KVM_CAP_ARM_SVE, KVM_CAP_SET_GUEST_DEBUG,
    };
    use kvm_ioctls::{Kvm, VcpuFd};
    use std::{collections::BTreeMap, sync::OnceLock};
    use trames_execution::aarch64_features::{decode, names, Registers};
    static PROFILE: OnceLock<Result<CpuCapabilities>> = OnceLock::new();

    fn registers(cpu: &VcpuFd) -> Result<Registers> {
        let read = |crm, op2| -> Result<u64> {
            let mut bytes = [0; 8];
            cpu.get_one_reg(system_register(3, 0, 0, crm, op2), &mut bytes)
                .map_err(|e| Error::context("read actual vCPU feature ID", e))?;
            Ok(u64::from_ne_bytes(bytes))
        };
        Ok(Registers {
            pfr0: read(4, 0)?,
            isar0: read(6, 0)?,
            isar1: read(6, 1)?,
            isar2: read(6, 2)?,
            mmfr1: read(7, 1)?,
            mmfr2: read(7, 2)?,
        })
    }
    fn probe() -> Result<CpuCapabilities> {
        let kvm = Kvm::new().map_err(|e| Error::context("open feature probe KVM", e))?;
        let vm = kvm
            .create_vm()
            .map_err(|e| Error::context("create feature probe VM", e))?;
        let cpu = vm
            .create_vcpu(0)
            .map_err(|e| Error::context("create feature probe vCPU", e))?;
        let mut target = kvm_vcpu_init::default();
        vm.get_preferred_target(&mut target)
            .map_err(|e| Error::context("feature probe target", e))?;
        cpu.vcpu_init(&target)
            .map_err(|e| Error::context("init feature probe vCPU", e))?;
        let r = registers(&cpu)?;
        let features = decode(r);
        if features.hwcap & 3 != 3 {
            return Err(Error("KVM execution requires native FP/ASIMD".into()));
        }
        let mut capabilities = BTreeMap::new();
        for (name, cap) in [
            ("sve", KVM_CAP_ARM_SVE),
            ("paca", KVM_CAP_ARM_PTRAUTH_ADDRESS),
            ("pacg", KVM_CAP_ARM_PTRAUTH_GENERIC),
            ("mte", KVM_CAP_ARM_MTE),
            ("guest_debug", KVM_CAP_SET_GUEST_DEBUG),
            ("counter_offset", kvm_bindings::KVM_CAP_COUNTER_OFFSET),
        ] {
            capabilities.insert(name.to_owned(), kvm.check_extension_raw(cap.into()) > 0);
        }
        Ok(CpuCapabilities {
            architecture: "aarch64",
            hwcap: features.hwcap,
            hwcap2: features.hwcap2,
            features: names(features).collect::<Vec<_>>().join(" "),
            kvm_capabilities: capabilities,
            registers: BTreeMap::from([
                ("id_aa64pfr0_el1".into(), r.pfr0),
                ("id_aa64isar0_el1".into(), r.isar0),
                ("id_aa64isar1_el1".into(), r.isar1),
                ("id_aa64isar2_el1".into(), r.isar2),
                ("id_aa64mmfr1_el1".into(), r.mmfr1),
                ("id_aa64mmfr2_el1".into(), r.mmfr2),
            ]),
        })
    }
    pub(crate) fn profile() -> &'static Result<CpuCapabilities> {
        PROFILE.get_or_init(probe)
    }
    /// Each worker's actual CPU must provide the advertised process profile.
    /// This runs only when creating a vCPU, never on a normal continuation.
    pub(crate) fn validate(cpu: &VcpuFd) -> Result<()> {
        let actual = decode(registers(cpu)?);
        let expected = profile().as_ref().map_err(|e| Error(e.to_string()))?;
        if actual.hwcap & expected.hwcap != expected.hwcap
            || actual.hwcap2 & expected.hwcap2 != expected.hwcap2
        {
            return Err(Error(
                "worker vCPU does not provide the advertised CPU profile".into(),
            ));
        }
        Ok(())
    }
}
#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
pub(crate) use native::{profile, validate};
