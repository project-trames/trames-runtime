// SPDX-License-Identifier: GPL-3.0-or-later
fn main() {
    println!("cargo::rustc-check-cfg=cfg(trames_thread_sanitizer)");
    if std::env::var("CARGO_CFG_SANITIZE")
        .is_ok_and(|value| value.split(',').any(|name| name == "thread"))
    {
        println!("cargo::rustc-cfg=trames_thread_sanitizer");
    }
}
