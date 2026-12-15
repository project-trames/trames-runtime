// SPDX-License-Identifier: GPL-3.0-or-later
//! Select production inputs from Cargo's resolved target graph. Keep device
//! implementations visible, without rewriting their host APIs as kernel calls.
use std::{collections::BTreeSet, path::Path, process::Command};

const TARGETS: &[&str] = &[
    "aarch64-unknown-none-softfloat",
    "x86_64-unknown-none",
    "aarch64-apple-darwin",
    "aarch64-apple-ios",
    "aarch64-linux-android",
    "aarch64-unknown-linux-gnu",
    "x86_64-unknown-linux-gnu",
    "x86_64-pc-windows-msvc",
];

// These implement device or platform services. Moving a crate here requires
// review. A new dependency enters the kernel check by default.
pub fn adapter(name: &str) -> bool {
    matches!(
        name,
        "trames-platform"
            | "trames-native"
            | "trames-accel"
            | "trames-audio"
            | "trames-video"
            | "trames-wayland"
            | "trames-vulkan"
            | "trames-x86_64"
    )
}

fn package(line: &str) -> (&str, &str, &str) {
    let (id, features) = line
        .split_once('\t')
        .expect("cargo tree package and features");
    let mut fields = id.split_whitespace();
    let name = fields.next().expect("package name");
    let version = fields.next().expect("package version");
    (name, version, features.trim_end_matches("(*)").trim_end())
}

pub fn resolve(report: bool) -> BTreeSet<String> {
    let mut crates = BTreeSet::new();
    for target in TARGETS {
        let mut tree = Command::new("cargo");
        tree.args([
            "tree",
            "--offline",
            "--locked",
            "-p",
            "trames-session",
            "--target",
            target,
            "--no-default-features",
            "--edges",
            "normal,no-proc-macro",
            "--prefix",
            "none",
            "--format",
            "{p}\t{f}",
        ]);
        if target.starts_with("x86_64-") {
            tree.args(["--features", "guest-amd64"]);
        }
        let out = tree.output().expect("invoke cargo tree");
        assert!(
            out.status.success(),
            "{target}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8(out.stdout).unwrap();
        let rows: BTreeSet<_> = stdout.lines().map(package).collect();
        assert!(rows.iter().any(|row| row.0 == "trames-session"));
        for (name, version, features) in rows {
            let role = if name.starts_with("trames-") {
                assert!(
                    Path::new("crates").join(name).join("src/lib.rs").is_file(),
                    "missing source for {name}"
                );
                crates.insert(name.to_owned());
                if adapter(name) {
                    "adapter"
                } else {
                    "kernel"
                }
            } else {
                "external"
            };
            if report {
                println!("{target}\t{role}\t{name}\t{version}\t{features}");
            }
        }
    }
    crates
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn package_identity_ignores_paths_and_repeated_subtrees() {
        assert_eq!(
            package("trames-shared v1.3.0 (/tmp/a b)\thosted,std-locks (*)"),
            ("trames-shared", "v1.3.0", "hosted,std-locks")
        );
        assert_eq!(package("lib v2.0.0\t (*)"), ("lib", "v2.0.0", ""));
        assert!(!adapter("trames-new"));
    }
}
