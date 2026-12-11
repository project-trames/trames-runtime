// SPDX-License-Identifier: GPL-3.0-or-later
//! Optional host/guest CNTVCT domain, fixed once before any VM vCPU exists.
use crate::{Error, Result};
use kvm_ioctls::{Cap, Kvm, VmFd};
use std::{os::fd::AsRawFd, sync::OnceLock};

pub(super) fn supported() -> bool {
    static SUPPORTED: OnceLock<bool> = OnceLock::new();
    *SUPPORTED.get_or_init(|| Kvm::new().is_ok_and(|kvm| kvm.check_extension(Cap::CounterOffset)))
}
pub(super) fn configure(vm: &VmFd) -> Result<()> {
    if !supported() {
        return Ok(());
    }
    // Linux UAPI _IOW(KVMIO, 0xb5, struct kvm_arm_counter_offset).
    // kvm-ioctls 0.25 has the capability but no wrapper for this cold VM ioctl.
    const SET_COUNTER_OFFSET: libc::c_ulong = 0x4010_aeb5;
    let offset = kvm_bindings::kvm_arm_counter_offset {
        counter_offset: 0,
        reserved: 0,
    };
    // SAFETY: the VM has no vCPUs yet and the exact initialized UAPI structure
    // remains live throughout the ioctl. Zero offset fixes all future vCPUs to
    // the existing host counter; no running timer/guest state is rewritten.
    if unsafe { libc::ioctl(vm.as_raw_fd(), SET_COUNTER_OFFSET as _, &offset) } < 0 {
        return Err(Error::context(
            "fix KVM counter domain",
            std::io::Error::last_os_error(),
        ));
    }
    Ok(())
}
pub(crate) fn sample() -> Option<trames_engine::ClockSample> {
    if !supported() {
        return None;
    }
    let frequency: u64;
    let ticks: u64;
    // SAFETY: the Linux AArch64 user counter ABI is the same one used by the
    // software executor. Every production VM is configured above before entry.
    unsafe {
        core::arch::asm!("mrs {0},cntfrq_el0",out(reg) frequency,options(nomem,nostack,preserves_flags));
        core::arch::asm!("isb; mrs {0},cntvct_el0",out(reg) ticks,options(nostack,preserves_flags));
    }
    (frequency != 0 && frequency <= u64::MAX / 1_000_000_000).then_some(
        trames_engine::ClockSample {
            ticks,
            frequency,
            includes_suspend: true,
        },
    )
}
