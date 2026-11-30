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
