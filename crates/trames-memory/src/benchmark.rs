// SPDX-License-Identifier: GPL-3.0-or-later
//! Optional manual diagnostics, excluded from production feature defaults.
#[cfg(all(unix, target_arch = "aarch64"))]
mod signals {
    use crate::{mmu::benchmark::Windows, NativeCodeFixups};
    use core::hint::black_box;
    use trames_shared::prelude::*;
    use trames_shared::time::Instant;
    macro_rules! sites {
        ($name:literal) => {
            core::arch::global_asm!(concat!(
                ".text\n.p2align 4\n.globl ",
                $name,
                "\n",
                $name,
                ":\n.rept 4096\n",
                // BTI c; LDR X0,[X0]; RET; NOP. Each recovery stays in its own
                // frame-free function and preserves the caller's Rust stack.
                ".inst 0xd503245f\n.inst 0xf9400000\n.inst 0xd65f03c0\n.inst 0xd503201f\n.endr\n"
            ));
        };
    }
    #[cfg(target_vendor = "apple")]
    sites!("_trames_memory_bench_sites");
    #[cfg(not(target_vendor = "apple"))]
    sites!("trames_memory_bench_sites");
    unsafe extern "C" {
        fn trames_memory_bench_sites(pointer: *const u64) -> u64;
    }
    fn measure(mut f: impl FnMut(), count: usize) -> f64 {
        let at = Instant::now();
        for _ in 0..count {
            f();
        }
        at.elapsed().as_nanos() as f64 / count as f64
    }
    pub(super) fn run() {
        let windows = Windows::new(1024).expect("fault window virtual budget");
        let base = trames_memory_bench_sites as *const () as usize;
        let pairs: Vec<_> = (0..4096)
            .map(|i| (base + i * 16 + 4, base + i * 16 + 8))
            .collect();
        // SAFETY: every pair names an exact static signed-image load and its
        // local RET. The token outlives every call; no Rust frame is skipped.
        let fixups = unsafe { NativeCodeFixups::register(&pairs) }.unwrap();
        let pc = pairs[4095].0;
        let miss = base + 12; // A real NOP PC with no registered fault site.
        let address = windows.last();
        assert!(Windows::contains(address));
        assert!(!Windows::contains(0));
        assert_eq!(crate::native_code::recovery(pc).unwrap().pc, pc + 4);
        assert!(crate::native_code::recovery(miss).is_none());
        let site_hit = measure(
            || {
                black_box(crate::native_code::recovery(black_box(pc)));
            },
            100_000,
        );
        let site_miss = measure(
            || {
                black_box(crate::native_code::recovery(black_box(miss)));
            },
            256,
        );
        let window_hit = measure(
            || {
                assert!(Windows::contains(black_box(address)));
            },
            100_000,
        );
        let window_miss = measure(
            || {
                assert!(!Windows::contains(black_box(0)));
            },
            4096,
        );
        // SAFETY: an aligned function entry in the static table above. Native
        // LDR and local RET only; the registered PROT_NONE CPU VA stays live.
        let load: unsafe extern "C" fn(*const u64) -> u64 = unsafe { core::mem::transmute(pc - 4) };
        let value = 42u64;
        assert_eq!(unsafe { load(&value) }, value);
        assert_eq!(unsafe { load(address as *const u64) }, address as u64);
        let fault = measure(
            || {
                assert_eq!(
                    unsafe { load(black_box(address) as *const u64) },
                    address as u64
                );
            },
            128,
        );
        std::println!(
            "B5 windows=1024 fixups=4096 site_hit_ns={site_hit:.3} site_miss_ns={site_miss:.3} window_hit_ns={window_hit:.3} window_miss_ns={window_miss:.3} actual_signal_fault_ns={fault:.3}"
        );
        drop(fixups);
        drop(windows);
    }
}
/// Measures real signal dispatch separately from registry lookup. Faulting
/// instructions are static image code, requiring no dynamic executable mapping.
pub fn signal_costs() {
    #[cfg(all(unix, target_arch = "aarch64"))]
    signals::run();
    #[cfg(not(all(unix, target_arch = "aarch64")))]
    std::println!("B5 actual_signal_fault=unsupported_arch");
}
