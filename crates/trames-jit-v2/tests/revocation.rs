// SPDX-License-Identifier: GPL-3.0-or-later
#![recursion_limit = "512"]
#![cfg(all(
    feature = "native-aarch64",
    target_arch = "aarch64",
    any(target_os = "android", target_os = "linux")
))]
#[path = "../../../tests/abi/revocation.rs"]
mod common;
#[test]
fn joined_mapping_revocation() {
    let mut engine = trames_jit_v2::Engine::default();
    engine.set_statistics(true);
    common::arm_joined::<trames_jit_v2::Cpu>(
        &mut engine,
        |worker| worker.set_statistics(true),
        |worker| {
            let stats = worker.stats;
            eprintln!("revocation worker {stats:?}");
            assert!(stats.native_entries >= 52);
            if trames_memory::host_mapping_granule() == 4096 {
                assert_eq!(stats.fallback_instructions, 0);
            }
        },
        |high| {
            // A 32 GiB address exceeds the standard 16 GiB fastmem window.
            // The cold retry and denied access must not retire an instruction.
            eprintln!("high address revocation {:?}", high.stats);
            assert!(high.stats.native_entries > 0);
            assert!(high.stats.fallback_instructions <= 2);
        },
    );
    // Unbounded blocks omit instruction accounting. Require actual native
    // entries and repaired fastmem faults, including a reprojection.
    let stats = engine.stats;
    eprintln!("{stats:?}");
    assert!(stats.native_entries > 0 && stats.fastmem_projections > 1);
    if trames_memory::host_mapping_granule() == 4096 {
        assert_eq!(stats.fallback_instructions, 0);
    }
}
