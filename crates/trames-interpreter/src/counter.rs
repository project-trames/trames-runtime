// SPDX-License-Identifier: GPL-3.0-or-later
//! One architectural counter domain shared by software CPU backends.
//! Linux/Android AArch64 uses its user counter ABI directly; other platforms
//! retain the continuous portable one-GHz counter. No task-local timer state is added.

#[inline]
pub fn frequency() -> u64 {
    #[cfg(all(
        target_arch = "aarch64",
        any(target_os = "linux", target_os = "android")
    ))]
    {
        let value;
        // Linux's arm64 user ABI also handles a trapped CNTFRQ read in-kernel.
        unsafe {
            std::arch::asm!("mrs {v},cntfrq_el0",v=out(reg)value,options(nomem,nostack,preserves_flags));
        }
        value
    }
    #[cfg(not(all(
        target_arch = "aarch64",
        any(target_os = "linux", target_os = "android")
    )))]
    {
        1_000_000_000
    }
}

#[inline]
pub fn read() -> u64 {
    #[cfg(all(
        target_arch = "aarch64",
        any(target_os = "linux", target_os = "android")
    ))]
    {
        let value;
        // The explicit counter instruction needs ordering with preceding code;
        // this is not an extra fence on ordinary guest loads/stores.
        unsafe {
            std::arch::asm!("isb", "mrs {v},cntvct_el0",v=out(reg)value,options(nostack,preserves_flags));
        }
        value
    }
    #[cfg(not(all(
        target_arch = "aarch64",
        any(target_os = "linux", target_os = "android")
    )))]
    {
        #[cfg(not(target_arch = "wasm32"))]
        {
            trames_shared::boottime::continuous().as_nanos() as u64
        }
        #[cfg(target_arch = "wasm32")]
        {
            crate::wasm::ticks()
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub fn sample() -> Option<trames_engine::ClockSample> {
    Some(trames_engine::ClockSample {
        ticks: read(),
        frequency: frequency(),
        includes_suspend: true,
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn calibration_and_guest_reads_share_one_counter_domain() {
        let before = super::read();
        let sample = super::sample().unwrap();
        let after = super::read();
        assert!(before <= sample.ticks && sample.ticks <= after);
        assert_eq!(sample.frequency, super::frequency());
        assert!(sample.frequency > 0);
    }
}
