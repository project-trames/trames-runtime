// SPDX-License-Identifier: GPL-3.0-or-later
fn main() {
    println!("cargo:rerun-if-changed=native/audio.mm");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        println!("cargo:rerun-if-changed=native/windows.cpp");
        cc::Build::new()
            .cpp(true)
            .file("native/windows.cpp")
            .flag_if_supported("/std:c++17")
            .flag_if_supported("/EHsc")
            .compile("trames_audio");
        println!("cargo:rustc-link-lib=winmm");
        return;
    }
    if std::env::var("CARGO_CFG_TARGET_VENDOR").as_deref() != Ok("apple") {
        return;
    }
    cc::Build::new()
        .cpp(true)
        .file("native/audio.mm")
        .flag("-std=c++17")
        .flag("-fobjc-arc")
        .warnings_into_errors(true)
        .compile("trames_audio");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        println!("cargo:rustc-link-lib=framework=CoreAudio");
        println!("cargo:rustc-link-lib=framework=AudioUnit");
    }
    // iOS exposes Audio Unit APIs through AudioToolbox, without an AudioUnit framework.
    for framework in ["AudioToolbox", "AVFoundation", "Foundation"] {
        println!("cargo:rustc-link-lib=framework={framework}");
    }
}
