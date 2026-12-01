// SPDX-License-Identifier: GPL-3.0-or-later
//! One cold host-process rollback option. Stable table/version policy is fixed.
use std::sync::OnceLock;
pub(crate) fn fast_paths() -> bool {
    static VALUE: OnceLock<bool> = OnceLock::new();
    *VALUE.get_or_init(|| {
        std::env::var("TRAMES_MEMORY_FAST_PATHS")
            .map_or(true, |v| !matches!(v.as_str(), "0" | "false" | "off"))
    })
}
