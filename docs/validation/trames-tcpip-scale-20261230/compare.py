#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Compare two product kernels against the same loopback iperf3 peer."""
import argparse
import csv
import json
import math
import os
from pathlib import Path
from statistics import median
import subprocess
import sys

BENCH = Path(__file__).resolve().parents[3] / "tests/abi/guest/session_net_bench.py"
CASES = ("host-reverse", "host")
STREAMS = (1, 8)
VERSIONS = ("0.18", "0.19")
METRICS = ("gbps", "cpu_s_per_gb", "p50_us", "p99_us")
FIELDS = ("round", "version", "case", "streams", "bytes", "seconds", *METRICS,
          "echo_n", "received_bytes_per_stream")


def measure(args, number, version):
    work = args.work / f"{number}-{version}"
    work.mkdir(parents=True)
    # Each kernel sees the same case order within a round.
    cases = CASES if number % 2 else CASES[::-1]
    streams = STREAMS if number % 3 else STREAMS[::-1]
    runner = args.previous if version == VERSIONS[0] else args.current
    cmd = [sys.executable, "-B", BENCH, runner, "--environment", args.environment,
           "--host-iperf", args.host_iperf, "--cpus", "8", "--memory-mib", "1024",
           "--samples", "1", "--seconds", "2", "--probe", "--raw", work,
           "--cases", *cases, "--streams", *map(str, streams)]
    print(f"Round {number} running {version}", file=sys.stderr, flush=True)
    env = os.environ.copy()
    env.pop("TRAMES_TEST_NET_PAIRS", None)
    result = work / "throughput.csv"
    with result.open("w") as out, (work / "monitor.log").open("w") as log:
        subprocess.run(cmd, stdout=out, stderr=log, env=env, check=True)
    with result.open() as f:
        rows = list(csv.DictReader(f))
    if [(r["case"], int(r["streams"])) for r in rows] != [(c, s) for c in cases for s in streams]:
        raise ValueError(f"unexpected run order in {result}")
    for row in rows:
        case, n = row["case"], int(row["streams"])
        raw = json.loads((work / f"{case}-{n}-0.json").read_text())
        counts = [s["receiver"]["bytes"] for s in raw["end"]["streams"]]
        size = int(row["bytes"])
        if (row["status"] != "ok" or abs(float(row["seconds"]) - 2) > 1
                or len(counts) != n or sum(counts) != size or min(counts) <= 0):
            raise ValueError(f"check duration and per-stream delivery in {result}")
        echo = sorted(raw["echo_us"])
        p50, p99 = (round(echo[math.ceil(p * len(echo)) - 1], 1) for p in (.5, .99))
        yield [number, version, case, n, size, row["seconds"], row["gbps"],
               round(raw["cli_cpu_seconds"] * 1e9 / size, 6), p50, p99,
               len(echo), " ".join(map(str, counts))]


def summarize(path):
    with path.open() as f:
        rows = list(csv.DictReader(f))
    writer = csv.writer(sys.stdout, lineterminator="\n")
    writer.writerow(["case", "streams", "version", *METRICS])
    for case in CASES:
        for n in STREAMS:
            for version in VERSIONS:
                group = [r for r in rows if (r["case"], int(r["streams"]), r["version"])
                         == (case, n, version)]
                if sorted(int(r["round"]) for r in group) != list(range(1, 7)):
                    raise ValueError(f"incomplete comparison in {path}")
                values = [median(float(r[k]) for r in group) for k in METRICS]
                writer.writerow([case, n, version, *(round(v, 3) for v in values)])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--summary", type=Path, help="only summarize an existing samples.csv")
    parser.add_argument("--previous", type=Path)
    parser.add_argument("--current", type=Path)
    parser.add_argument("--host-iperf", type=Path)
    parser.add_argument("--work", type=Path)
    parser.add_argument("--environment", default="bench")
    args = parser.parse_args()
    if args.summary:
        summarize(args.summary)
        return
    if not all((args.previous, args.current, args.host_iperf, args.work)):
        parser.error("supply --previous, --current, --host-iperf and --work to collect samples")
    args.work.mkdir(parents=True)
    samples = args.work / "samples.csv"
    with samples.open("x") as output:
        writer = csv.writer(output, lineterminator="\n")
        writer.writerow(FIELDS)
        for number in range(1, 7):
            for version in VERSIONS if number % 2 else VERSIONS[::-1]:
                writer.writerows(measure(args, number, version))
                output.flush()
    summarize(samples)


if __name__ == "__main__":
    main()
