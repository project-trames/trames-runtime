// SPDX-License-Identifier: GPL-3.0-or-later
use std::{env, fs, path::PathBuf, process::Command};
fn run(command: &mut Command) {
    let status = command.status().expect("run x86 guest assembler/linker");
    assert!(status.success(), "x86 guest assembler/linker failed");
}
fn main() {
    for file in ["src/monitor.S", "src/layout.h"] {
        println!("cargo:rerun-if-changed={file}");
    }
    println!("cargo:rerun-if-env-changed=TRAMES_X86_CLANG");
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let mut constants = String::new();
    for line in fs::read_to_string("src/layout.h").unwrap().lines() {
        let words: Vec<_> = line.split_whitespace().collect();
        if words.first() == Some(&"#define") {
            assert_eq!(words.len(), 3);
            let value = u64::from_str_radix(words[2].strip_prefix("0x").unwrap(), 16).unwrap();
            constants += &format!("pub const {}: u64 = {value:#x};\n", words[1]);
        }
    }
    fs::write(out.join("layout.rs"), constants).unwrap();
    let rustc = env::var_os("RUSTC").unwrap();
    let sysroot = Command::new(&rustc)
        .args(["--print", "sysroot"])
        .output()
        .unwrap();
    assert!(sysroot.status.success());
    let host = env::var("HOST").unwrap();
    let lld_name = if host.contains("windows") {
        "rust-lld.exe"
    } else {
        "rust-lld"
    };
    let lld = PathBuf::from(String::from_utf8(sysroot.stdout).unwrap().trim())
        .join(format!("lib/rustlib/{host}/bin/{lld_name}"));
    let clang = env::var_os("TRAMES_X86_CLANG").unwrap_or_else(|| "clang".into());
    run(Command::new(clang)
        .args(["--target=x86_64-linux-gnu", "-c", "src/monitor.S", "-o"])
        .arg(out.join("monitor.o")));
    run(Command::new(lld)
        .args([
            "-flavor",
            "gnu",
            "-m",
            "elf_x86_64",
            "-Ttext=0",
            "--image-base=0",
            "--oformat=binary",
            "-e",
            "_start",
            "-o",
        ])
        .arg(out.join("monitor.bin"))
        .arg(out.join("monitor.o")));
    assert_eq!(fs::metadata(out.join("monitor.bin")).unwrap().len(), 4096);
}
