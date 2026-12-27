#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Alternate two auto-queue builds or repeatedly force all eight streams onto one queue."""

import argparse
import csv
import math
from pathlib import Path
from statistics import median
import sys

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "trames-tcpip-queues-20261227"))
from compare import CASES, QUEUE, TCP, run

VERSIONS = ("0.6", "0.7")
SIDES = ("client", "server")


def schedule(n, pressure, versions=VERSIONS, cases=CASES):
    for i in range(n):
        if pressure:
            yield i + 1, 1, "one", "bulk:8"
            continue
        offset = i % len(cases)
        for case in cases[offset:] + cases[:offset]:
            order = versions if (i + cases.index(case)) % 2 == 0 else versions[::-1]
            for pos, version in enumerate(order, 1):
                yield i + 1, pos, version, case


def measure(args):
    pressure = args.old is None
    if args.rounds < 1 or (not pressure and args.rounds % 2):
        raise ValueError("use complete pairs of AB and BA rounds")
    binaries = {args.versions[0]: args.old, args.versions[1]: args.new, "one": args.new}
    writer = None
    for i, pos, version, case in schedule(args.rounds, pressure, args.versions, args.cases):
        print(i, version, case, file=sys.stderr, flush=True)
        # Both releases negotiate queues. Use the same fixture, checks,
        # CPU accounting and counter parser for both sides of every pair.
        args.new = binaries[version].resolve()
        mode = "one" if pressure else "auto"
        row = dict(round=i, position=pos, **run(args, mode, case))
        row["config"] = version
        if writer is None:
            writer = csv.DictWriter(sys.stdout, row, lineterminator="\n")
            writer.writeheader()
        writer.writerow(row)
        sys.stdout.flush()


def summarize(path, versions=VERSIONS, cases=CASES):
    with path.open(newline="") as f:
        rows = list(csv.DictReader(f))
    if not rows:
        raise ValueError(f"empty file {path}")
    pressure = rows[0]["config"] == "one"
    n = int(rows[-1]["round"])
    if (n < 1 or (pressure and cases != CASES) or (not pressure and n % 2)
            or len(rows) != n * (1 if pressure else len(cases) * len(versions))):
        raise ValueError(f"incomplete pairs in {path}")
    groups = {}
    for expected, r in zip(schedule(n, pressure, versions, cases), rows):
        case, version = r["case"], r["config"]
        if (int(r["round"]), int(r["position"]), version, case) != expected:
            raise ValueError(r)
        if not all(0 < float(r[k]) < math.inf
                   for k in ("bytes", "seconds", "MB_s", "cpu_s", "cpu_ms_MB")):
            raise ValueError(r)
        if (int(r["probes"]) > 0) != case.startswith(("rtt", "mixed")):
            raise ValueError(r)
        if not 0 <= float(r["p50_us"]) <= float(r["p99_us"]) < math.inf:
            raise ValueError(r)
        limit = 1 if pressure else int(case.split(":")[1]) + int(case.startswith("mixed"))
        for s in SIDES:
            q = [int(r[f"{s}_queues_{k}"]) for k in QUEUE]
            t = [int(r[f"{s}_tcp_{k}"]) for k in TCP]
            if min(q + t) < 0 or not 1 <= q[0] <= min(limit, q[1]) or t[0] == 0:
                raise ValueError(r)
        groups.setdefault((case, version), []).append(r)

    print(path, len(rows), "verified samples")
    print("case config MB/s CPU-ms/MB p50-us p99-us tx-C tx-S retrans drops queue-drops waits")
    for (case, version), records in sorted(groups.items()):
        values = (median(float(r[k]) for r in records)
                  for k in ("MB_s", "cpu_ms_MB", "p50_us", "p99_us"))
        tx = [sum(int(r[f"{s}_tcp_tx"]) for r in records) for s in SIDES]
        totals = [sum(int(r[f"{s}_{k}"]) for r in records for s in SIDES)
                  for k in ("tcp_retrans", "tcp_fabric_dropped", "queues_dropped", "queues_waits")]
        print(case, version, *(f"{v:.3f}" for v in values), *tx, *totals)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--versions", nargs=2, default=VERSIONS, metavar=("OLD", "NEW"))
    parser.add_argument("--case", choices=CASES, help="compare or verify one workload in isolation")
    subs = parser.add_subparsers(dest="action", required=True)
    for name in ("compare", "pressure"):
        p = subs.add_parser(name)
        if name == "compare":
            p.add_argument("old", type=Path)
        else:
            p.set_defaults(old=None)
        p.add_argument("new", type=Path)
        p.add_argument("--seconds", type=float, default=1.0 if name == "compare" else 0.75)
        p.add_argument("--rounds", type=int, default=8 if name == "compare" else 40)
        p.add_argument("--echoes", type=int, default=10000)
    subs.add_parser("summary").add_argument("files", type=Path, nargs="+")
    args = parser.parse_args()
    if args.case and args.action == "pressure":
        parser.error("the pressure test always uses eight streams on one queue")
    args.cases = (args.case,) if args.case else CASES
    if len(set(args.versions)) < 2 or "one" in args.versions:
        parser.error("choose distinct version labels other than 'one'")
    if args.action == "summary":
        for path in args.files:
            summarize(path, args.versions, args.cases)
    elif not 0 < args.seconds < 30 or args.echoes < 1:
        parser.error("use a positive send window under 30 seconds and a positive echo count")
    else:
        measure(args)
