#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Run the receive allocation counter in a separate binary."""
import csv
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile

HERE = Path(__file__).resolve().parent
RUNTIME = HERE.parents[2]
CORE = RUNTIME / "vendor/trames-tcpip/crates/trames-tcpip-core"


def source():
    streams = (CORE / "tests/streams.rs").read_text().split("#[test]", 1)[0]
    probe = (RUNTIME / "tests/fixtures/ethernet-allocations.rs").read_text()
    counter = probe[:probe.index("pub(super) fn profile")]
    for name in ("ACTIVE", "CALLS", "BYTES"):
        counter = counter.replace(f"static {name}:", f"pub(super) static {name}:")
    main = (HERE / "read-cost.rs").read_text()
    return ("#![allow(unused_imports, dead_code)]\n" + streams
            + "\nmod counter {\n" + counter + "}\n" + main)


def main():
    with tempfile.TemporaryDirectory() as tmp:
        out = Path(tmp)
        (out / "main.rs").write_text(source())
        (out / "Cargo.toml").write_text(f"""[workspace]
[package]
name = "tcp-read-allocations"
version = "0.0.0"
edition = "2024"
publish = false
[[bin]]
name = "tcp-read-allocations"
path = "main.rs"
[features]
bomalloc = []
[dependencies]
trames-tcpip-core = {{ path = {json.dumps(str(CORE))} }}
""")
        result = subprocess.check_output(
            ["cargo", "run", "--offline", "--release"], cwd=out, text=True,
            env=dict(os.environ, CARGO_TARGET_DIR=str(out / "target")))
    rows = list(csv.DictReader(result.splitlines()))
    if len(rows) != 24:
        raise ValueError("incomplete set of measurements")
    for a, b in zip(rows[::2], rows[1::2]):
        if (a["ip"] != b["ip"] or a["packets"] != b["packets"]
                or a["mode"] != "owned" or b["mode"] != "retain"
                or int(a["kept"]) != 0 or int(b["kept"]) < 60 * 1024):
            raise ValueError(f"unexpected pair {a}, {b}")
    sys.stdout.write(result)


if __name__ == "__main__":
    main()
