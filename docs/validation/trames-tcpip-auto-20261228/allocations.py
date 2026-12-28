#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Count allocation requests while enqueueing and polling a fresh private TCP queue."""
import argparse
import csv
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile

HERE = Path(__file__).resolve().parent
CURRENT = HERE.parents[2]
CORE = Path("vendor/trames-tcpip/crates/trames-tcpip-core")
FIELDS = "ip packets mss tags path received enqueue_calls enqueue_bytes poll_calls poll_bytes".split()


def source():
    streams = (CURRENT / CORE / "tests/streams.rs").read_text().split("#[test]", 1)[0]
    probe = (CURRENT / "tests/fixtures/ethernet-allocations.rs").read_text()
    counter = probe[:probe.index("pub(super) fn profile")]
    for name in ("ACTIVE", "CALLS", "BYTES"):
        counter = counter.replace(f"static {name}:", f"pub(super) static {name}:")
    main = (HERE / "allocations.rs").read_text()
    return "#![allow(unused_imports, dead_code)]\n" + streams + "\nmod counter {\n" + counter + "}\n" + main


def run(root, version):
    core = (root / CORE).resolve(strict=True)
    with tempfile.TemporaryDirectory() as tmp:
        out = Path(tmp)
        (out / "main.rs").write_text(source())
        (out / "Cargo.toml").write_text(f"""[workspace]
[package]
name = "tcp-queue-allocations"
version = "0.0.0"
edition = "2024"
publish = false
[[bin]]
name = "tcp-queue-allocations"
path = "main.rs"
[features]
borrowed = []
bomalloc = []
[dependencies]
trames-tcpip-core = {{ version = "={version}.0", path = {json.dumps(str(core))} }}
""")
        command = ["cargo", "run", "--offline", "--release"]
        if version == "0.9":
            command += ["--features", "borrowed"]
        result = subprocess.check_output(command, cwd=out, text=True,
                                         env=dict(os.environ, CARGO_TARGET_DIR=str(out / "target")))
    rows = list(csv.DictReader(result.splitlines(), fieldnames=FIELDS))
    if len(rows) != (64 if version == "0.9" else 32):
        raise ValueError("unexpected row count")
    return rows


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("previous", type=Path, help="Runtime with TCP/IP 0.8")
    args = parser.parse_args()
    writer = csv.DictWriter(sys.stdout, ["version", *FIELDS], lineterminator="\n")
    writer.writeheader()
    reference = {}
    for version, root in [("0.8", args.previous), ("0.9", CURRENT)]:
        for row in run(root, version):
            key = tuple(row[k] for k in ("ip", "packets", "mss", "tags"))
            if version == "0.8":
                reference[key] = row["received"]
            if (row["received"] != reference[key]
                    or (row["tags"] == "alternate" and row["received"] != row["packets"])):
                raise ValueError(f"unexpected receive count {row}")
            writer.writerow(dict(version=version, **row))


if __name__ == "__main__":
    main()
