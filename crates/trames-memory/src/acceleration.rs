// SPDX-License-Identifier: GPL-3.0-or-later
//! One cold host-process rollback option. Stable table/version policy is fixed.
#[cfg(target_os = "none")]
pub(crate) const fn fast_paths() -> bool {
    true
}

#[cfg(not(target_os = "none"))]
pub(crate) fn fast_paths() -> bool {
    use std::sync::OnceLock;
    static VALUE: OnceLock<bool> = OnceLock::new();
    *VALUE.get_or_init(|| {
        std::env::var("TRAMES_MEMORY_FAST_PATHS")
            .map_or(true, |v| !matches!(v.as_str(), "0" | "false" | "off"))
    })
}
