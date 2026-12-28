#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Classify retransmissions in temporary copies of two Runtime workspaces."""
import argparse
import csv
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile

VERSIONS = ("0.7", "0.8")
FIELDS = ("sent", "retrans", "syn", "tail", "rto", "dsack", "fabric_drops", "queue_drops")


def edit(file, old, new):
    src = file.read_text()
    if src.count(old) != 1:
        raise ValueError(f"unexpected source at {file}")
    file.write_text(src.replace(old, new))


def build(source, root):
    root.mkdir()
    for path in ("Cargo.toml", "Cargo.lock", "rust-toolchain.toml", "scripts/benchmark-ethernet.py",
                 "tests/fixtures/ethernet-throughput.rs", "tests/fixtures/ethernet-process.rs",
                 "tests/fixtures/ethernet-allocations.rs"):
        (root / path).parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(source / path, root / path)
    for path in ("crates", "vendor/trames-tcpip", "vendor/bomalloc", "vendor/ext4-view",
                 "vendor/wayland-backend", "vendor/wayland-scanner", "vendor/wayland-sys",
                 "vendor/wayland-server"):
        shutil.copytree(source / path, root / path, ignore=shutil.ignore_patterns("target", ".git"))
    core = root / "vendor/trames-tcpip/crates/trames-tcpip-core/src"
    edit(core / "iface/mod.rs", "    pub retrans_segs: u64,", """    pub retrans_segs: u64,
    pub diag_tail: u64,
    pub diag_rto: u64,""")
    edit(core / "iface/virtual_tcp.rs", "        totals.retrans_segs += delta.retrans_segs;",
         """        totals.retrans_segs += delta.retrans_segs;
        totals.diag_tail += delta.diag_tail;
        totals.diag_rto += delta.diag_rto;""")
    branch = "                self.tx.rto = Some(now + self.path.rto());\n                cx.counters.retrans_segs += 1;"
    edit(core / "socket/tcp/output.rs", branch, branch + """
                cx.counters.diag_tail += tail as u64;
                cx.counters.diag_rto += (rto && !tail) as u64;""")
    hook = '        eprintln!(\n            "wire-tcp {side}'
    edit(root / "tests/fixtures/ethernet-process.rs", hook, """        eprintln!(
            "probe-counts {side} {} {} {} {} {} {}",
            tcp.out_segs, tcp.retrans_segs, tcp.syn_retrans, tcp.diag_tail, tcp.diag_rto, tcp.dsack_recv
        );
""" + hook)
    env = dict(os.environ, CARGO_TARGET_DIR=str(root / "target"), CARGO_NET_OFFLINE="true")
    path = subprocess.check_output([sys.executable, "-IB", "scripts/benchmark-ethernet.py", "--build-only"],
                                   cwd=root, env=env, text=True)
    return Path(path.strip())


def test(binary):
    env = dict(os.environ, TRAMES_BENCH_WIRE_STATS="1")
    for name in ("TRAMES_BENCH_WIRE_QUEUES", "TRAMES_BENCH_WIRE_PEER"):
        env.pop(name, None)
    run = subprocess.run([binary, "1", "4", "10000", "cross_process_wire:tcp:bulk:8"],
                         env=env, check=True, capture_output=True, text=True, timeout=90)
    result, = csv.DictReader(run.stdout.splitlines())
    size = int(result["received_bytes"])
    if result["status"] != "ok" or size <= 0 or size != int(result["sent_bytes"]):
        raise ValueError(result)
    counts = {"bytes": size}
    for side in ("client", "server"):
        values, = re.findall(fr"^probe-counts {side} ([0-9 ]+)$", run.stderr, re.MULTILINE)
        fabric, = re.findall(fr"^wire-tcp {side} .*fabric_dropped=(\d+)", run.stderr, re.MULTILINE)
        queue, = re.findall(fr"^wire-queues {side} .*dropped=(\d+)", run.stderr, re.MULTILINE)
        numbers = [*map(int, values.split()), int(fabric), int(queue)]
        if len(numbers) != len(FIELDS) or numbers[1] < sum(numbers[2:5]):
            raise ValueError(numbers)
        counts.update({f"{side}_{k}": v for k, v in zip(FIELDS, numbers)})
    return counts


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("old", type=Path)
    parser.add_argument("new", type=Path)
    parser.add_argument("--versions", nargs=2, default=VERSIONS, metavar=("OLD", "NEW"))
    parser.add_argument("--pairs", type=int, default=8)
    args = parser.parse_args()
    if args.pairs < 2 or args.pairs % 2 or args.versions[0] == args.versions[1]:
        parser.error("use two different labels and an even number of pairs")
    with tempfile.TemporaryDirectory(prefix="tcp-retries-") as d:
        binaries = {v: build(p.resolve(), Path(d) / str(i))
                    for i, (v, p) in enumerate(zip(args.versions, [args.old, args.new]))}
        writer = None
        for i in range(args.pairs):
            for v in args.versions[::1 - 2 * (i % 2)]:
                row = dict(pair=i + 1, version=v, **test(binaries[v]))
                if writer is None:
                    writer = csv.DictWriter(sys.stdout, fieldnames=list(row), lineterminator="\n")
                    writer.writeheader()
                writer.writerow(row)
                sys.stdout.flush()


if __name__ == "__main__":
    main()
