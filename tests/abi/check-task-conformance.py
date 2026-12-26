#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Run scoped session regressions against this Runtime checkout alone.

The existing ARM interpreter supplies the test CPU, exactly as the product's
kernel-conformance target does. This neither executes amd64 nor changes pins.
"""
import argparse
from pathlib import Path
import re
import subprocess

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument('--out', type=Path, required=True, help='temporary harness directory')
parser.add_argument('--filter', action='append', help='repeat for several scoped runs')
args = parser.parse_args()
root = Path(__file__).resolve().parents[2]
out = args.out.resolve()
out.mkdir(parents=True, exist_ok=True)
manifest = (root / 'crates/trames-session/Cargo.toml').read_text()
# Preserve the target sections. The real Session selects Hosted queue
# and lock implementations there, independently of the guest ISA.
blocks = re.findall(r'^\[(?:features|(?:target\.[^\n]+\.)?(?:dev-)?dependencies)\]\n.*?(?=^\[|\Z)',
                    manifest, re.M | re.S)
dependencies = re.sub(r'path = "([^"]+)"',
                      lambda m: 'path = "' + str((root / 'crates/trames-session' / m[1]).resolve()) + '"',
                      '\n'.join(blocks))
generated = f'''[package]
name = "trames-amd64-task-conformance"
version = "0.0.0"
edition = "2021"
build = "build.rs"
[workspace]
[lib]
path = "{root}/crates/trames-session/src/lib.rs"
[dev-dependencies.trames-cpu]
package = "trames-interpreter"
path = "{root}/crates/trames-interpreter"
[dev-dependencies.trames-bridge]
path = "{root}/crates/trames-bridge"
{dependencies}
[patch.crates-io]
wayland-backend = {{ path = "{root}/vendor/wayland-backend" }}
wayland-sys = {{ path = "{root}/vendor/wayland-sys" }}
wayland-server = {{ path = "{root}/vendor/wayland-server" }}
wayland-scanner = {{ path = "{root}/vendor/wayland-scanner" }}
'''
cargo = out / 'Cargo.toml'
changed = not cargo.exists() or cargo.read_text() != generated
if changed:
    cargo.write_text(generated)
(out / 'build.rs').write_text('''fn main() {
    println!("cargo:rustc-cfg=trames_interpreter_conformance");
    println!("cargo:rustc-check-cfg=cfg(trames_interpreter_conformance)");
}
''')
common = ['--offline', '--manifest-path', str(out / 'Cargo.toml')]
if changed or not (out / 'Cargo.lock').exists():
    # Seed the standalone harness with the exact Runtime dependency versions.
    # Generating a fresh lock can reject pinned versions in an offline index.
    (out / 'Cargo.lock').write_bytes((root / 'Cargo.lock').read_bytes())
    subprocess.run(['cargo', 'tree', '--depth', '0', *common],
                   cwd=root, stdout=subprocess.DEVNULL, check=True)
for selected in args.filter or ['process::birth::tests']:
    subprocess.run(['cargo', 'test', '--locked', *common, '--lib', selected], cwd=root, check=True)
