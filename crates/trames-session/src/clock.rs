// SPDX-License-Identifier: GPL-3.0-or-later
//! Bind the read-only vDSO clock page to the original session clock authority.
use crate::profile::Cpu;
use std::time::Instant;
#[cfg(not(feature = "guest-amd64"))]
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use trames_memory::{Memory, MemoryError};
#[cfg(not(feature = "guest-amd64"))]
fn sample<C: Cpu>(
    origin: Instant,
    boot: trames_linux::Boottime,
    mono: &trames_shared::monotonic::Monotonic,
) -> trames_linux::vdso::TimeBase {
    if mono.paused() {
        return Default::default();
    }
    let mut best = None;
    for _ in 0..8 {
        let before = Instant::now();
        let Some(counter) = C::clock_sample() else {
            break;
        };
        let wall = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let continuous = boot.elapsed();
        let guest = mono.now();
        let after = Instant::now();
        let width = after.duration_since(before);
        let elapsed = guest
            .saturating_duration_since(origin)
            .saturating_sub(width / 2);
        if best.as_ref().is_none_or(|(previous, _)| width < *previous) {
            best = Some((
                width,
                trames_linux::vdso::TimeBase {
                    counter_includes_suspend: counter.includes_suspend,
                    counter: counter.ticks,
                    frequency: counter.frequency,
                    seconds: elapsed.as_secs(),
                    nanos: elapsed.subsec_nanos() as u64,
                    realtime_seconds: wall.as_secs(),
                    realtime_nanos: wall.subsec_nanos() as u64,
                    boot_seconds: continuous.as_secs(),
                    boot_nanos: continuous.subsec_nanos() as u64,
                },
            ));
        }
    }
    best.filter(|(width, _)| *width <= Duration::from_micros(1))
        .map(|(_, time)| time)
        .unwrap_or_default()
}
#[cfg(not(feature = "guest-amd64"))]
pub(super) fn initialize<C: Cpu>(
    memory: &mut Memory,
    linux: &mut trames_linux::Linux,
    origin: Instant,
) -> Result<(), MemoryError> {
    if let Some(clock) = &linux.vdso_clock {
        // Resume the same publication/sequence even when the saved guest PC is
        // inside a vDSO read. Replacing it could reuse a prior sequence number.
        clock.invalidate_random();
        clock.refresh();
        return Ok(());
    }
    let base = linux
        .auxiliary
        .chunks_exact(16)
        .find(|p| u64::from_le_bytes(p[..8].try_into().unwrap()) == trames_linux::vdso::AUXV)
        .map(|p| u64::from_le_bytes(p[8..].try_into().unwrap()));
    let Some(base) = base else {
        linux.vdso_clock = None;
        return Ok(());
    };
    let boot = linux.boot_clock();
    let mono = linux.vfs.monotonic.clone();
    let origin = mono.epoch(origin);
    linux.vdso_clock = trames_linux::vdso::bind(
        memory,
        base,
        std::sync::Arc::new(move || sample::<C>(origin, boot, &mono)),
    )?;
    if let Some(clock) = &linux.vdso_clock {
        linux.vfs.monotonic.observe(clock.clone());
    }
    Ok(())
}

#[cfg(feature = "guest-amd64")]
#[allow(clippy::extra_unused_type_parameters)] // Same compile-time CPU entry as ARM.
pub(super) fn initialize<C: Cpu>(
    _: &mut Memory,
    linux: &mut trames_linux::Linux,
    _: Instant,
) -> Result<(), MemoryError> {
    // Baseline amd64 vDSO contains native SYSCALL stubs, without an ARM counter page.
    linux.vdso_clock = None;
    Ok(())
}
