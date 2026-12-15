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

fn dependencies(root: &str, target: &str) -> String {
    let mut tree = Command::new("cargo");
    tree.args([
        "tree",
        "--offline",
        "--locked",
        "-p",
        root,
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
    if root == "trames-session" && target.starts_with("x86_64-") {
        tree.args(["--features", "guest-amd64"]);
    }
    let out = tree.output().expect("invoke cargo tree");
    assert!(
        out.status.success(),
        "{target}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

fn host_dependency(name: &str, features: &str) -> bool {
    adapter(name)
        || matches!(name, "libc" | "parking_lot" | "parking_lot_core")
        || features
            .split(',')
            .any(|f| matches!(f, "hosted" | "std-locks" | "std"))
}

// Session still brings external services into its full graph. Audit these
// roots separately to catch regressions before Session itself is freestanding.
pub fn check_memory() {
    for target in TARGETS.iter().filter(|t| t.contains("-none")) {
        let graph = dependencies("trames-elf", target);
        let rows: BTreeSet<_> = graph.lines().map(package).collect();
        for required in ["trames-elf", "trames-memory", "trames-shared"] {
            assert!(
                rows.iter().any(|row| row.0 == required),
                "{target} lost {required}"
            );
        }
        for (name, _, features) in rows {
            assert!(
                !host_dependency(name, features),
                "{target} ELF/memory graph depends on {name} [{features}]"
            );
        }
    }
}

pub fn resolve(report: bool) -> BTreeSet<String> {
    let mut crates = BTreeSet::new();
    for target in TARGETS {
        let stdout = dependencies("trames-session", target);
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
    fn detect_host_adapters_and_transitive_features() {
        assert!(host_dependency("trames-platform", ""));
        assert!(host_dependency("trames-shared", "default,hosted,std-locks"));
        assert!(host_dependency("parking_lot", ""));
        assert!(host_dependency("bitflags", "serde,std"));
        assert!(!host_dependency("trames-execution", "elf-input"));
        assert!(!host_dependency("hashbrown", "alloc"));
    }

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
