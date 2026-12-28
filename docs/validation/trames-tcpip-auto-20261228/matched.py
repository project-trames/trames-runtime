#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Compare echo latency at equal application write targets on four bulk streams."""
import argparse
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile

HERE = Path(__file__).resolve().parent
CURRENT = HERE.parents[2]
DRIVER = HERE.parent / "trames-tcpip-pacing-20261228/ab.py"


def fixture(root):
    # Only the sender in a temporary copy of the fixture changes. Charge
    # actual accepted bytes against a common monotonic start time. A late
    # writer can catch up. Never pace the independent echo connection.
    for name in ("scripts/benchmark-ethernet.py", "tests/fixtures/ethernet-throughput.rs",
                 "tests/fixtures/ethernet-process.rs", "tests/fixtures/ethernet-allocations.rs",
                 "rust-toolchain.toml"):
        (root / name).parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(CURRENT / name, root / name)
    file = root / "tests/fixtures/ethernet-process.rs"
    text = file.read_text()
    init = "let mut echoes = Vec::new();"
    send = "match p.a.send(&data) {"
    if text.count(init) != 1 or text.count(send) != 1:
        raise ValueError("check the bulk write loop in the current fixture")
    text = text.replace(init, init + """
                        let rate: u64 = std::env::var("TRAMES_BENCH_FLOW_MB_S")
                            .unwrap().parse().unwrap();""")
    file.write_text(text.replace(send, """let due = start + Duration::from_nanos(bytes * 1000 / rate);
                            if let Some(delay) = due.checked_duration_since(Instant::now()) {
                                std::thread::sleep(delay);
                                if Instant::now() >= end {
                                    break;
                                }
                            }
                            """ + send))


def build(temp, tree, version):
    manifest = (tree / "vendor/trames-tcpip/Cargo.toml").read_text()
    found = re.search(r'^version\s*=\s*"([^"]+)"', manifest, re.MULTILINE)
    if not found or found[1] != version + ".0":
        raise ValueError(f"expected trames-tcpip {version}.0 in {tree}")
    env = dict(os.environ, CARGO_TARGET_DIR=str(temp / version), CARGO_NET_OFFLINE="true")
    path = subprocess.check_output([
        sys.executable, "-IB", temp / "scripts/benchmark-ethernet.py",
        "--runtime", tree.resolve(), "--build-only",
    ], env=env, text=True)
    return Path(path.strip())


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("previous", type=Path, help="Runtime checkout containing 0.8.0")
    parser.add_argument("output", type=Path, help="fresh output directory")
    args = parser.parse_args()
    args.output.mkdir(parents=True, exist_ok=False)
    with tempfile.TemporaryDirectory() as directory:
        temp = Path(directory)
        fixture(temp)
        old = build(temp, args.previous, "0.8")
        new = build(temp, CURRENT, "0.9")
        cmd = [sys.executable, "-IB", DRIVER, "--versions", "0.8", "0.9", "--case", "mixed:4"]
        for rate in (1000, 1300):
            env = dict(os.environ, TRAMES_BENCH_FLOW_MB_S=str(rate))
            file = args.output / f"linux-matched-{rate}.csv"
            with file.open("x") as output:
                subprocess.run([*cmd, "compare", old, new, "--rounds", "16",
                                "--seconds", "4", "--echoes", "10000"],
                               env=env, stdout=output, check=True)
            subprocess.run([*cmd, "summary", file], check=True)


if __name__ == "__main__":
    main()
