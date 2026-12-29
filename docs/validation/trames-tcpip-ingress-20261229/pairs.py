#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Alternate two builds of ethernet-throughput. Use local loopback only."""
import argparse
import csv
import io
import os
from pathlib import Path
import re
import resource
import subprocess
import sys
import time

CASES = [
    *(f"gateway_nat:tcp:download:{n}" for n in (1, 4, 8)),
    *(f"cross_process_wire:tcp:bulk:{n}" for n in (1, 4, 8)),
    "cross_process_wire:tcp:mixed:4",
    "internal_unix_link:tcp:bulk:4",
]


def cpu():
    usage = resource.getrusage(resource.RUSAGE_CHILDREN)
    return usage.ru_utime + usage.ru_stime


def measure(binary, case, seconds, wire_stats):
    path, protocol, test, flows = case.split(":")
    # The gateway case uses 2 * 4096 chunks of 64 KiB plus a 17-byte tail
    # per stream. Only the time-based cases use the selected window.
    scale = "2" if test == "download" else str(seconds)
    env = os.environ.copy()
    env.pop("TRAMES_BENCH_WIRE_PEER", None)
    env.pop("TRAMES_BENCH_WIRE_QUEUES", None)
    env.pop("TRAMES_BENCH_WIRE_STATS", None)
    if wire_stats:
        env["TRAMES_BENCH_WIRE_STATS"] = "1"
    start, used = time.monotonic(), cpu()
    p = subprocess.run([binary, "1", scale, "2000", case], text=True,
                       capture_output=True, timeout=90, env=env)
    wall, cost = time.monotonic() - start, cpu() - used
    if p.returncode:
        sys.stderr.write(p.stderr)
        p.check_returncode()
    row, = csv.DictReader(io.StringIO(p.stdout))
    assert (row["path"], row["protocol"], row["test"], row["flows"]) == (
        path, protocol, test, flows)
    assert row["status"] == "ok" and row["received_bytes"] == row["sent_bytes"]
    assert int(row["received_bytes"]) > 0 and float(row["seconds"]) > 0
    if test == "download":
        assert int(row["received_bytes"]) == int(flows) * (512 * 1024**2 + 17)
    counters = dict(re.findall(r"(\w+)=(\d+)", p.stderr))
    if test == "download":
        assert int(counters["dropped"]) == 0
    stats = []
    if wire_stats:
        if path == "cross_process_wire":
            tcp = re.findall(r"wire-tcp (?:server|client) tx=(\d+) rx=\d+ retrans=(\d+) fabric_dropped=(\d+)", p.stderr)
            queues = re.findall(r"wire-queues (?:server|client) .*?dropped=(\d+)", p.stderr)
            assert len(tcp) == len(queues) == 2, p.stderr
            stats = [sum(map(int, field)) for field in (*zip(*tcp), queues)]
        else:
            stats = [""] * 4
    # Process CPU includes connection setup, validation, drain and teardown.
    # The fixture start/stop clocks define the payload interval separately.
    return [row[k] for k in ("seconds", "received_bytes", "received_units",
                             "p50_us", "p99_us")] + [
        f"{wall:.6f}", f"{cost:.6f}",
        counters.get("samples", ""),
        *(counters.get(k, "") if test == "download" else ""
          for k in ("waits", "payload", "batches", "logical", "dropped")),
        *stats,
    ]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("before", type=Path)
    parser.add_argument("after", type=Path)
    parser.add_argument("--pairs", type=int, default=6)
    parser.add_argument("--seconds", type=int, default=1,
                        help="nominal send window for Wire and Unix link samples")
    parser.add_argument("--wire-stats", action="store_true",
                        help="record combined Wire endpoint counters after the timed transfer")
    parser.add_argument("--only", choices=CASES, action="append")
    args = parser.parse_args()
    if args.seconds < 1 or args.pairs < 1:
        parser.error("use positive values for seconds and pairs")
    out = csv.writer(sys.stdout, lineterminator="\n")
    header = ("case pair order version seconds bytes reads p50_us p99_us wall_s cpu_s "
              "echoes waits offloaded_payload batches logical dropped").split()
    if args.wire_stats:
        header += "tcp_tx tcp_retrans fabric_drops queue_drops".split()
    out.writerow(header)
    bins = [("before", args.before.resolve()), ("after", args.after.resolve())]
    cases = args.only or CASES
    for pair in range(args.pairs):
        for i, case in enumerate(cases):
            print(pair + 1, case, file=sys.stderr, flush=True)
            for order, (version, binary) in enumerate(bins[::-1] if (pair + i) % 2 else bins):
                result = measure(binary, case, args.seconds, args.wire_stats)
                out.writerow([case, pair + 1, order + 1, version, *result])
                sys.stdout.flush()


if __name__ == "__main__":
    main()
