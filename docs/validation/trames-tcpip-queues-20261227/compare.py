#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Compare two Ethernet fixture binaries, rotating all three configurations."""

import argparse
import csv
import itertools
import os
from pathlib import Path
import re
import resource
import subprocess
import sys

CASES = ("bulk:1", "bulk:4", "bulk:8", "mixed:4", "rtt:1")
ORDERS = list(itertools.permutations(("0.5", "one", "auto")))
QUEUE = ("peak", "activations", "tx", "rx", "dropped", "waits", "wait_ns")
TCP = ("tx", "rx", "retrans", "fabric_dropped")


def cpu():
    usage = resource.getrusage(resource.RUSAGE_CHILDREN)
    return usage.ru_utime + usage.ru_stime


def stats(stderr, category, side, keys, required):
    prefix = f"wire-{category} {side} "
    records = [line for line in stderr.splitlines() if line.startswith(prefix)]
    if not records and not required:
        return {f"{side}_{category}_{k}": "" for k in keys}
    if len(records) != 1:
        raise RuntimeError(f"expected one {prefix}record\n{stderr}")
    data = dict(re.findall(r"(\w+)=(\d+)", records[0]))
    return {f"{side}_{category}_{k}": int(data[k]) for k in keys}


def run(args, config, case):
    env = dict(os.environ, TRAMES_BENCH_WIRE_STATS="1")
    env.pop("TRAMES_BENCH_WIRE_QUEUES", None)
    env.pop("TRAMES_BENCH_WIRE_PEER", None)
    if config == "one":
        env["TRAMES_BENCH_WIRE_QUEUES"] = "1"
    exe = args.old if config == "0.5" else args.new
    start = cpu()
    p = subprocess.run(
        [exe, "1", str(args.seconds), str(args.echoes), f"cross_process_wire:tcp:{case}"],
        env=env, capture_output=True, text=True, timeout=90,
    )
    used = cpu() - start
    if p.returncode:
        raise RuntimeError(f"{exe} {case} exited {p.returncode}\n{p.stderr}")
    row, = csv.DictReader(p.stdout.splitlines())
    size = int(row["received_bytes"])
    if (row["status"] != "ok" or size <= 0 or size != int(row["sent_bytes"])
            or f"{row['test']}:{row['flows']}" != case):
        raise ValueError(row)
    seconds = float(row["seconds"])
    probes = 0
    if case.startswith("mixed"):
        probes = int(re.search(r"wire-echo samples=(\d+)", p.stderr)[1])
    elif case.startswith("rtt"):
        probes = args.echoes
    result = dict(
        config=config, case=case, seconds=row["seconds"], bytes=size,
        MB_s=f"{size / seconds / 1e6:.3f}", cpu_s=f"{used:.6f}",
        cpu_ms_MB=f"{used * 1e9 / size:.5f}", probes=probes,
        p50_us=row["p50_us"], p99_us=row["p99_us"],
    )
    for side in ("client", "server"):
        result.update(stats(p.stderr, "tcp", side, TCP, True))
        result.update(stats(p.stderr, "queues", side, QUEUE, config != "0.5"))
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("old", type=Path)
    parser.add_argument("new", type=Path)
    parser.add_argument("--rounds", type=int, default=6)
    parser.add_argument("--seconds", type=float, default=1.0)
    parser.add_argument("--echoes", type=int, default=10000)
    args = parser.parse_args()
    args.old, args.new = args.old.resolve(), args.new.resolve()
    if args.rounds < 1 or not 0 < args.seconds < 30 or args.echoes < 1:
        parser.error("use at least one round and echo, and a send window under 30 seconds")
    writer = None
    for i in range(args.rounds):
        offset = i % len(CASES)
        for case in CASES[offset:] + CASES[:offset]:
            for pos, config in enumerate(ORDERS[(i + CASES.index(case)) % len(ORDERS)]):
                print(i + 1, case, config, file=sys.stderr, flush=True)
                row = dict(round=i + 1, position=pos + 1, **run(args, config, case))
                if writer is None:
                    writer = csv.DictWriter(sys.stdout, row.keys(), lineterminator="\n")
                    writer.writeheader()
                writer.writerow(row)
                sys.stdout.flush()


if __name__ == "__main__":
    main()
