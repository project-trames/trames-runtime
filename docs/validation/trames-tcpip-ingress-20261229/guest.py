#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Compare two staged Mac CLIs using the same stopped, prepared Alpine guest."""
import argparse
import csv
import json
from pathlib import Path
import subprocess
import sys


def collect(folder, version, pair, order):
    name = f"{version}-{pair}"
    with (folder / f"{name}.csv").open() as f:
        rows = list(csv.DictReader(f))
    assert [(r["case"], int(r["streams"])) for r in rows] == [
        ("host-reverse", 1), ("host-reverse", 4), ("host", 1), ("host", 4), ("download", 1)]
    for r in rows:
        assert r["status"] == "ok" and r["arch"] == "aarch64"
        assert r["cpus"] == "2" and r["memory_mib"] == "1024"
        r.update(pair=pair, order=order, version=version)
        counts = []
        if r["case"] == "download":
            assert int(r["bytes"]) == 256 * 1024**2
        else:
            filename = f'{r["case"]}-{r["streams"]}-0.json'
            end = json.loads((folder / f"{name}-raw" / filename).read_text())["end"]
            counts = [s["receiver"]["bytes"] for s in end["streams"]]
            assert len(counts) == int(r["streams"]) and min(counts) > 0
            assert sum(counts) == int(r["bytes"]) == end["sum_received"]["bytes"]
        for i in range(4):
            r[f"flow{i+1}_bytes"] = counts[i] if i < len(counts) else ""
        yield r


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("folder", type=Path, help="new folder for measurements or existing results")
    parser.add_argument("--measure", nargs=2, type=Path, metavar=("BEFORE", "AFTER"))
    parser.add_argument("--host-iperf", type=Path)
    parser.add_argument("--environment", default="bench")
    parser.add_argument("--pairs", type=int, default=6)
    args = parser.parse_args()
    bench = Path(__file__).resolve().parents[3] / "tests/abi/guest/session_net_bench.py"
    if args.measure:
        if not args.host_iperf:
            parser.error("--measure requires --host-iperf")
        args.folder.mkdir()
    writer = None
    for pair in range(1, args.pairs+1):
        names = ["before", "after"]
        order = names if pair % 2 else names[::-1]
        for position, name in enumerate(order, 1):
            if args.measure:
                output = args.folder / f"{name}-{pair}.csv"
                with output.open("x") as f:
                    subprocess.run([
                        sys.executable, "-BI", bench, args.measure[names.index(name)].resolve(),
                        "--environment", args.environment, "--host-iperf", args.host_iperf.resolve(),
                        "--raw", args.folder.resolve() / f"{name}-{pair}-raw", "--samples", "1",
                        "--seconds", "4", "--cases", "host-reverse", "host", "download",
                        "--streams", "1", "4", "--mib", "256",
                    ], stdout=f, check=True)
            for row in collect(args.folder, name, pair, position):
                if writer is None:
                    writer = csv.DictWriter(sys.stdout, fieldnames=list(row), lineterminator="\n")
                    writer.writeheader()
                writer.writerow(row)
                sys.stdout.flush()


if __name__ == "__main__":
    main()
