// SPDX-License-Identifier: GPL-3.0-or-later
fn main() {
    println!("cargo:rerun-if-changed=native/video.mm");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        println!("cargo:rerun-if-changed=native/d3d11.cpp");
        println!("cargo:rerun-if-changed=guest/picture.h");
        // The Apple cross-check has no Windows SDK. Native builds always
        // compile and link the backend.
        if std::env::var("HOST").unwrap().contains("windows") {
            cc::Build::new()
                .cpp(true)
                .file("native/d3d11.cpp")
                .flag_if_supported("/std:c++17")
                .flag_if_supported("/EHsc")
                .compile("trames_video");
        }
        for name in ["d3d11", "dxgi", "dxguid", "d3dcompiler"] {
            println!("cargo:rustc-link-lib={name}");
        }
        return;
    }
    if std::env::var("CARGO_CFG_TARGET_VENDOR").as_deref() != Ok("apple") {
        return;
    }
    cc::Build::new()
        .cpp(true)
        .file("native/video.mm")
        .flag("-std=c++17")
        .flag("-fobjc-arc")
        .warnings(true)
        .warnings_into_errors(true)
        .compile("trames_video");
    for framework in [
        "VideoToolbox",
        "CoreMedia",
        "CoreVideo",
        "Metal",
        "IOSurface",
        "Foundation",
    ] {
        println!("cargo:rustc-link-lib=framework={framework}");
    }
}
