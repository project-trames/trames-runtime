// SPDX-License-Identifier: GPL-3.0-or-later
//! Subsystem rollback sampled only at existing cold admissions.
pub(crate) fn enabled() -> bool {
    static VALUE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *VALUE.get_or_init(|| {
        std::env::var("TRAMES_VULKAN_FAST_PATHS")
            .map_or(true, |v| !matches!(v.as_str(), "0" | "false" | "off"))
    })
}
