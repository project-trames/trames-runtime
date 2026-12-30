#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Compare two Guest TCP placement policies using a shared instrumented monitor."""
import argparse
import csv
import itertools
import json
import math
import os
from pathlib import Path
from statistics import median
import subprocess
import sys

BENCH = Path(__file__).resolve().parents[3] / "tests/abi/guest/session_net_bench.py"
CASES = ("host", "host6", "host-reverse", "host6-reverse")
POLICIES = ("original", "rotated")
FIELDS = ("round", "policy", "case", "streams", "offset", "echo_port", "bulk_port", "local_ports",
          "seconds", "bytes", "gbps", "cpu_s_gb", "echo_n", "p50_us", "p99_us", "max_us",
          "over_5ms", "bulk_pairs", "other_pair", "rx", "tx", "rx_full", "stream_bytes")


def statistics(args, raw, row, offset):
    flows = raw["start"]["connected"]
    sizes = [s["receiver"]["bytes"] for s in raw["end"]["streams"]]
    bulk_port, = {s["remote_port"] for s in flows}
    size = int(row["bytes"])
    n = int(row["streams"])
    echo = sorted(raw["echo_us"])
    port = raw["echo_port"]
    queues = sorted(raw["ethernet_queues"], key=lambda d: d["pair"])
    if (len(queues) != 8 or not all(q["pair"] == i and q["pairs"] == 8 and q["gso"]
                                    and q["refill"] for i, q in enumerate(queues))):
        raise ValueError("expected all eight instrumented GSO queues")
    if (row["status"] != "ok" or abs(float(row["seconds"]) - args.seconds) > 1
            or len(sizes) != n or min(sizes) <= 0 or sum(sizes) != size
            or len(echo) < 10 or min(echo) <= 0 or not math.isfinite(max(echo))
            or port // 256 != bulk_port // 256 or (port - bulk_port) % 8 != offset):
        raise ValueError(f"unexpected measurement {row}")
    busy = [q["pair"] for q in queues if max(q["rx_bytes"], q["tx_bytes"]) > 1048576]
    if not 1 <= len(busy) <= n:
        raise ValueError(f"unexpected bulk pairs {busy}")
    # One outstanding echo at a time. Only classify a different pair if
    # it carried enough descriptors in both directions for the full sample.
    other = any(q["pair"] not in busy and min(q["rx"], q["tx"]) >= len(echo) for q in queues)

    def join(values):
        return " ".join(map(str, values))

    return [port, bulk_port, join(s["local_port"] for s in flows), row["seconds"], size,
            row["gbps"], round(raw["cli_cpu_seconds"] * 1e9 / size, 5), len(echo),
            *(round(echo[math.ceil(len(echo) * p) - 1], 2) for p in (.5, .99, 1)),
            sum(t > 5000 for t in echo), join(busy), int(other),
            *(join(q[k] for q in queues) for k in ("rx", "tx", "no_buffer")), join(sizes)]


def measure(args, iteration, name, runner, offset):
    path = args.work / f"{iteration + 1}-{name}-{offset}"
    path.mkdir()
    cases = args.cases if iteration % 4 < 2 else args.cases[::-1]
    cmd = [sys.executable, "-B", args.bench, runner, "--environment", args.environment,
           "--host-iperf", args.host_iperf, "--cpus", "8", "--memory-mib", "1024",
           "--samples", "1", "--seconds", str(args.seconds), "--raw", path, "--cases", *cases,
           "--streams", str(args.streams), "--probe", "--probe-port-offset", str(offset)]
    env = os.environ.copy()
    env.pop("TRAMES_TEST_NET_PAIRS", None)
    with (path / "monitor.log").open("w") as log:
        result = subprocess.run(cmd, stdout=subprocess.PIPE, stderr=log, text=True,
                                env=env, check=True)
    rows = list(csv.DictReader(result.stdout.splitlines()))
    if [(r["case"], int(r["streams"])) for r in rows] != [(case, args.streams) for case in cases]:
        raise ValueError(f"unexpected run order in {path}")
    for row in rows:
        case = row["case"]
        raw = json.loads((path / f"{case}-{args.streams}-0.json").read_text())
        yield [iteration + 1, name, case, args.streams, offset, *statistics(args, raw, row, offset)]


def check(row):
    def numbers(field):
        return list(map(int, row[field].split()))

    n = int(row["streams"])
    size = int(row["bytes"])
    port, bulk = int(row["echo_port"]), int(row["bulk_port"])
    times = [float(row[k]) for k in ("p50_us", "p99_us", "max_us")]
    seconds, rate, cpu = [float(row[k]) for k in ("seconds", "gbps", "cpu_s_gb")]
    rx, tx, full = [numbers(k) for k in ("rx", "tx", "rx_full")]
    busy = numbers("bulk_pairs")
    payloads = numbers("stream_bytes")
    count = int(row["echo_n"])
    if (row["case"] not in CASES or row["policy"] not in POLICIES
            or n not in (1, 8) or int(row["round"]) < 1
            or port // 256 != bulk // 256 or port == bulk or (port - bulk) % 8 != int(row["offset"])
            or len(numbers("local_ports")) != n or len(set(numbers("local_ports"))) != n
            or len(payloads) != n or min(payloads) < 1 or sum(payloads) != size
            or not all(math.isfinite(v) and v > 0 for v in [*times, seconds, rate, cpu])
            or abs(rate - 8 * size / seconds / 1e9) > 1e-6
            or count < 10 or times != sorted(times) or not 0 <= int(row["over_5ms"]) <= count
            or any(len(ns) != 8 or min(ns) < 0 for ns in (rx, tx, full))
            or not 1 <= len(busy) <= n or busy != sorted(set(busy)) or min(busy) < 0 or max(busy) >= 8
            or int(row["other_pair"]) != any(k not in busy and min(rx[k], tx[k]) >= count
                                             for k in range(8))):
        raise ValueError(f"inconsistent sample {row}")


def by_offset(rows):
    """Weight each port offset equally. The unit is one whole run."""
    if ({int(r["offset"]) for r in rows} != set(range(8))
            or {r["case"] for r in rows} != set(CASES)
            or any(int(r["streams"]) != 1 for r in rows)):
        raise ValueError("expected the full single-stream offset sweep")
    print("case offsets policy n gbps cpu_s_gb p99_us p99_over_1ms other_pair")
    for case, (label, offsets), policy in itertools.product(
            CASES, (("all", range(8)), ("2", [2]), ("except_2", [0, 1, 3, 4, 5, 6, 7])),
            POLICIES):
        group = [r for r in rows if r["case"] == case and int(r["offset"]) in offsets
                 and r["policy"] == policy]
        print(case, label, policy, len(group),
              *(round(median(float(r[k]) for r in group), 3)
                for k in ("gbps", "cpu_s_gb", "p99_us")),
              sum(float(r["p99_us"]) > 1000 for r in group),
              sum(int(r["other_pair"]) for r in group))


def report(path, combine=False):
    with path.open() as f:
        reader = csv.DictReader(f)
        if tuple(reader.fieldnames) != FIELDS:
            raise ValueError("unexpected columns")
        rows = list(reader)
    if not rows:
        raise ValueError("empty table")
    for row in rows:
        check(row)
    rounds = list(range(1, max(int(r["round"]) for r in rows) + 1))
    if len(rows) != (len(rounds) * len(POLICIES) * len({r["case"] for r in rows})
                     * len({r["streams"] for r in rows}) * len({r["offset"] for r in rows})):
        raise ValueError("incomplete measurement grid")
    print("case streams offset policy n gbps cpu_s_gb p50_us p99_us other_pair full_width")
    for case, n, offset, name in itertools.product(
            *(sorted({r[key] for r in rows}) for key in ("case", "streams", "offset")), POLICIES):
        group = [r for r in rows if (r["case"], r["streams"], r["offset"], r["policy"])
                 == (case, n, offset, name)]
        if sorted(int(r["round"]) for r in group) != rounds:
            raise ValueError(f"missing or duplicate measurements for {case} {n} {offset} {name}")
        print(case, n, offset, name, len(group),
              *(round(median(float(r[k]) for r in group), 3)
                for k in ("gbps", "cpu_s_gb", "p50_us", "p99_us")),
              sum(int(r["other_pair"]) for r in group),
              sum(len(r["bulk_pairs"].split()) == int(n) for r in group))
    if combine:
        by_offset(rows)


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--summary", type=Path, help="validate a recorded CSV and print per-case medians")
    p.add_argument("--combine", action="store_true", help="also summarize all eight single-stream offsets")
    p.add_argument("--work", type=Path)
    p.add_argument("--runners", nargs=2, type=Path, metavar=("ORIGINAL", "ROTATED"))
    p.add_argument("--bench", type=Path, default=BENCH)
    p.add_argument("--environment", default="bench")
    p.add_argument("--host-iperf", type=Path)
    p.add_argument("--cases", nargs="+", choices=CASES, default=CASES)
    p.add_argument("--offsets", type=int, nargs="+", choices=range(8), default=[2, 4])
    p.add_argument("--rounds", type=int, default=8)
    p.add_argument("--seconds", type=int, default=4)
    p.add_argument("--streams", type=int, choices=[1, 8], default=1)
    args = p.parse_args()
    if args.summary:
        return report(args.summary, args.combine)
    if not (args.work and args.runners and args.host_iperf and args.seconds >= 2
            and args.rounds > 0):
        p.error("provide a fresh work directory, both runners, host iperf3 and valid durations")
    args.work.mkdir()
    with (args.work / "samples.csv").open("x") as f:
        w = csv.writer(f, lineterminator="\n")
        w.writerow(FIELDS)
        for i in range(args.rounds):
            runners = list(zip(POLICIES, args.runners))
            if i % 2:
                runners.reverse()
            for offset in (args.offsets if i % 4 < 2 else args.offsets[::-1]):
                for policy, runner in runners:
                    print(i + 1, policy, offset, file=sys.stderr, flush=True)
                    w.writerows(measure(args, i, policy, runner, offset))
                    f.flush()
    report(args.work / "samples.csv", args.combine)


if __name__ == "__main__":
    main()
