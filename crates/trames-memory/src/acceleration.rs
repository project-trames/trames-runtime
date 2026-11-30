// SPDX-License-Identifier: GPL-3.0-or-later
//! Cold process configuration; no ordinary scalar access reads these flags.
use std::sync::OnceLock;
fn enabled(name: &str) -> bool {
    std::env::var(name).map_or(true, |v| !matches!(v.as_str(), "0" | "false" | "off"))
}
pub(crate) fn anonymous_windows() -> bool {
    static VALUE: OnceLock<bool> = OnceLock::new();
    *VALUE.get_or_init(|| enabled("TRAMES_MEMORY_ANONYMOUS_WINDOWS"))
}
#[cfg(feature = "native-code")]
pub(crate) fn direct_exports() -> bool {
    static VALUE: OnceLock<bool> = OnceLock::new();
    *VALUE.get_or_init(|| enabled("TRAMES_MEMORY_DIRECT_EXPORTS"))
}

pub(crate) fn view_tlb_slots() -> usize {
    static VALUE: OnceLock<usize> = OnceLock::new();
    *VALUE.get_or_init(|| {
        std::env::var("TRAMES_MEMORY_VIEW_TLB_SLOTS")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .filter(|v| matches!(v, 256 | 512 | 1024 | 2048 | 4096))
            .unwrap_or(2048)
    })
}
pub(crate) fn reuse_tlb() -> bool {
    static VALUE: OnceLock<bool> = OnceLock::new();
    *VALUE.get_or_init(|| enabled("TRAMES_MEMORY_TLB_REUSE"))
}
pub(crate) fn idempotent_exports() -> bool {
    static VALUE: OnceLock<bool> = OnceLock::new();
    *VALUE.get_or_init(|| enabled("TRAMES_MEMORY_IDEMPOTENT_EXPORTS"))
}

pub(crate) fn lazy_versions() -> bool {
    static VALUE: OnceLock<bool> = OnceLock::new();
    *VALUE.get_or_init(|| enabled("TRAMES_MEMORY_LAZY_VERSIONS"))
}

/// Coarse memory accelerator control, sampled only at cold snapshot creation.
pub(crate) fn fast_paths() -> bool {
    static VALUE: OnceLock<bool> = OnceLock::new();
    *VALUE.get_or_init(|| enabled("TRAMES_MEMORY_FAST_PATHS"))
}
