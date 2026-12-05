// SPDX-License-Identifier: GPL-3.0-or-later
use sha2::{Digest, Sha256};
use std::{
    fs,
    path::{Path, PathBuf},
};
fn main() {
    let root = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap()).join("../..");
    let (target, machine, dir) = if cfg!(feature = "guest-amd64") {
        (
            "x86_64-unknown-linux-musl",
            62u16,
            root.join("target/guest-cli/amd64"),
        )
    } else {
        (
            "aarch64-unknown-linux-musl",
            183u16,
            root.join("target/guest-cli"),
        )
    };
    let record = dir.join("manifest.json");
    let binary = dir.join("trames");
    println!("cargo:rerun-if-changed={}", record.display());
    println!("cargo:rerun-if-changed={}", binary.display());
    let mut paths = vec![
        root.join("Cargo.lock"),
        root.join("rust-toolchain.toml"),
        root.join("crates/trames-control/Cargo.toml"),
    ];
    fn scan(p: &Path, paths: &mut Vec<PathBuf>) {
        for e in fs::read_dir(p).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                scan(&p, paths)
            } else if p.extension().is_some_and(|e| e == "rs") {
                paths.push(p);
            }
        }
    }
    scan(&root.join("crates/trames-control/src"), &mut paths);
    // The Python producer uses POSIX relative names. Windows joins/read_dir
    // can otherwise mix both separators and disagree on identical source bytes.
    let mut paths: Vec<_> = paths
        .into_iter()
        .map(|p| {
            let name = p
                .strip_prefix(&root)
                .unwrap()
                .iter()
                .map(|part| part.to_str().unwrap())
                .collect::<Vec<_>>()
                .join("/");
            (name, p)
        })
        .collect();
    paths.sort_by(|a, b| a.0.cmp(&b.0));
    let mut hash = Sha256::new();
    for (name, p) in paths {
        if p.is_file() {
            println!("cargo:rerun-if-changed={}", p.display());
            hash.update(name.as_bytes());
            hash.update([0]);
            hash.update(fs::read(p).unwrap());
        }
    }
    let producer = if cfg!(feature = "guest-amd64") {
        "python3 scripts/build-guest-cli.py --arch amd64"
    } else {
        "python3 scripts/build-guest-cli.py"
    };
    let raw = fs::read(&record).unwrap_or_else(|_| {
        panic!("Missing guest CLI artifact. Run {producer} in the runtime before Cargo.")
    });
    let value: serde_json::Value =
        serde_json::from_slice(&raw).expect("invalid guest CLI manifest");
    assert_eq!(
        value["target"], target,
        "Guest CLI target does not match the selected guest ABI"
    );
    let bytes = fs::read(&binary).expect("missing guest CLI binary");
    assert!(
        bytes.len() >= 64
            && bytes[..7] == *b"\x7fELF\x02\x01\x01"
            && bytes[18..20] == machine.to_le_bytes(),
        "Guest CLI must be an ELF for the selected guest ABI"
    );
    assert_eq!(
        value["source_sha256"],
        format!("{:x}", hash.finalize()),
        "Guest CLI sources changed: run {producer}"
    );
    assert_eq!(
        value["binary_sha256"],
        format!("{:x}", Sha256::digest(&bytes)),
        "Guest CLI artifact hash mismatch"
    );
    let binary = fs::canonicalize(binary).unwrap();
    println!("cargo:rustc-env=TRAMES_GUEST_CLI={}", binary.display());
}
