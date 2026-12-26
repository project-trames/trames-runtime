// SPDX-License-Identifier: GPL-3.0-or-later
//! Select production inputs from Cargo's resolved target graph. Keep device
//! implementations visible, without rewriting their host APIs as kernel calls.
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    process::Command,
};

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

// These two kernel crates are pinned as one standalone workspace.
pub fn source_root(name: &str) -> PathBuf {
    let root = match name {
        "trames-tcpip-core" | "trames-tcpip-wire" => "vendor/trames-tcpip/crates",
        _ => "crates",
    };
    Path::new(root).join(name).join("src")
}

// These implement device or platform services. Moving a crate here requires
// review. A new dependency enters the kernel check by default.
pub fn adapter(name: &str) -> bool {
    matches!(name, "trames-platform" | "trames-wayland" | "trames-x86_64")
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
    if matches!(
        root,
        "trames-session" | "trames-linux" | "trames-vfs" | "trames-accel"
    ) && target.starts_with("x86_64-")
    {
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
        || matches!(
            name,
            "libc" | "parking_lot" | "parking_lot_core" | "ash" | "libloading"
        )
        || features
            .split(',')
            .any(|f| matches!(f, "hosted" | "std-locks" | "std"))
}

// Check the entire Session dependency closure, then each independent root.
// This tests feature selection even while porting Session's own worker code.
pub fn check_freestanding() {
    let roots: &[(&str, &[&str])] = &[
        (
            "trames-accel",
            &["trames-native", "trames-memory", "trames-bridge"],
        ),
        (
            "trames-session",
            &[
                "trames-linux",
                "trames-vulkan",
                "trames-accel",
                "trames-engine",
            ],
        ),
        ("trames-vulkan", &["trames-memory", "trames-graphics"]),
        ("trames-audio", &["trames-memory"]),
        ("trames-video", &["trames-memory", "trames-graphics"]),
        ("trames-graphics", &["trames-memory"]),
        ("trames-elf", &["trames-memory", "trames-execution"]),
        ("trames-engine", &["trames-memory", "trames-execution"]),
        (
            "trames-net",
            &[
                "trames-kernel-net",
                "trames-memory",
                "trames-tcpip-core",
                "trames-tcpip-wire",
            ],
        ),
        (
            "trames-vfs",
            &["trames-kernel-files", "trames-net", "trames-memory"],
        ),
        (
            "trames-linux",
            &["trames-elf", "trames-kernel", "trames-vfs", "trames-net"],
        ),
    ];
    for target in TARGETS.iter().filter(|t| t.contains("-none")) {
        for &(root, required) in roots {
            let graph = dependencies(root, target);
            let rows: BTreeSet<_> = graph.lines().map(package).collect();
            for name in [root, "trames-shared"].iter().chain(required) {
                assert!(
                    rows.iter().any(|row| row.0 == *name),
                    "{target} {root} lost {name}"
                );
            }
            for (name, _, features) in rows {
                if name == "trames-memory" {
                    assert!(
                        !features.split(',').any(|f| f == "default"),
                        "{target} {root} uses default memory features"
                    );
                }
                if root == "trames-linux" && name == "trames-kernel" {
                    assert!(
                        features.split(',').any(|f| f == "tasks"),
                        "{target} Linux lost the task graph"
                    );
                }
                // VFS consumes the no_std DXG ABI from trames-platform.
                // No host features or transitive dependencies are exempt.
                let dxg = matches!(root, "trames-vfs" | "trames-linux" | "trames-session")
                    && name == "trames-platform"
                    && features.is_empty();
                assert!(
                    dxg || !host_dependency(name, features),
                    "{target} {root} depends on {name} [{features}]"
                );
            }
        }
    }
}

fn check_session(target: &str, rows: &BTreeSet<(&str, &str, &str)>) {
    let hosted = !target.contains("-none");
    for name in [
        "trames-session",
        "trames-accel",
        "trames-native",
        "trames-vulkan",
        "trames-audio",
        "trames-video",
        "trames-graphics",
        "trames-engine",
        "trames-kernel",
        "trames-shared",
        "trames-linux",
        "trames-vfs",
        "trames-net",
        "trames-tcpip-core",
        "trames-tcpip-wire",
        "trames-elf",
        "trames-memory",
    ] {
        let features = rows
            .iter()
            .find(|row| row.0 == name)
            .unwrap_or_else(|| panic!("{target} Session lost {name}"))
            .2;
        let has = |f| features.split(',').any(|feature| feature == f);
        if name == "trames-kernel" {
            assert!(has("tasks"), "{target} Session lost the task graph");
        }
        if !hosted {
            assert!(
                !host_dependency(name, features),
                "{target} Session enabled {name} [{features}]"
            );
        } else if matches!(name, "trames-kernel" | "trames-shared") {
            assert!(has("hosted"), "{target} Session lost Hosted {name}");
        }
        if matches!(
            name,
            "trames-session" | "trames-linux" | "trames-vfs" | "trames-accel" | "trames-kernel"
        ) {
            assert_eq!(
                has("guest-amd64"),
                target.starts_with("x86_64-"),
                "{target} {name} ABI"
            );
        }
    }
}

pub fn resolve(report: bool) -> BTreeSet<String> {
    let mut crates = BTreeSet::new();
    for target in TARGETS {
        let stdout = dependencies("trames-session", target);
        let rows: BTreeSet<_> = stdout.lines().map(package).collect();
        check_session(target, &rows);
        for (name, version, features) in rows {
            let role = if name.starts_with("trames-") {
                assert!(
                    source_root(name).join("lib.rs").is_file(),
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
