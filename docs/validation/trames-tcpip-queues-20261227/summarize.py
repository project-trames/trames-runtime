#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Verify complete rotations, then report medians for each five-case comparison."""

import argparse
import csv
import math
from pathlib import Path
from statistics import median

from compare import CASES, ORDERS, QUEUE, TCP


def summarize(path):
    with path.open(newline="") as f:
        data = list(csv.DictReader(f))
    keys = {(int(r["round"]), r["case"], r["config"]): r for r in data}
    rounds, extra = divmod(len(data), len(CASES) * 3)
    if len(keys) != len(data) or extra or not rounds or rounds % len(ORDERS):
        raise ValueError(f"{path} needs complete sets of six rounds")
    for i in range(rounds):
        for k, case in enumerate(CASES):
            for j, name in enumerate(ORDERS[(i + k) % len(ORDERS)]):
                r = keys[i + 1, case, name]
                if int(r["position"]) != j + 1 or int(r["bytes"]) <= 0:
                    raise ValueError(r)
                latency = case.startswith(("mixed", "rtt"))
                if ((int(r["probes"]) > 0) != latency
                        or not 0 <= float(r["p50_us"]) <= float(r["p99_us"])):
                    raise ValueError(r)
                for metric in ("seconds", "MB_s", "cpu_s", "cpu_ms_MB"):
                    if not 0 < float(r[metric]) < math.inf:
                        raise ValueError(r)
                flows = int(case.split(":")[1]) + int(case.startswith("mixed"))
                for side in ("client", "server"):
                    tcp = [int(r[f"{side}_tcp_{key}"]) for key in TCP]
                    q = [r[f"{side}_queues_{key}"] for key in QUEUE]
                    if min(tcp) < 0 or (name == "0.5" and any(q)):
                        raise ValueError(r)
                    if name != "0.5":
                        peak, activations, _, _, dropped, *_ = map(int, q)
                        limit = 1 if name == "one" else flows
                        if (not 1 <= peak <= min(activations, limit)
                                or min(map(int, q)) < 0
                                or dropped > int(r[f"{side}_tcp_fabric_dropped"])):
                            raise ValueError(r)
    print(path, len(data), "samples")
    print("case config MB/s CPU-ms/MB p50-us p99-us peaks-C/S drops retrans")
    for case in CASES:
        for name in ("0.5", "one", "auto"):
            rows = [keys[i + 1, case, name] for i in range(rounds)]
            measurements = [median(float(r[k]) for r in rows)
                            for k in ("MB_s", "cpu_ms_MB", "p50_us", "p99_us")]
            peaks = [max(int(r[s + "_queues_peak"] or 0) for r in rows)
                     for s in ("client", "server")]
            totals = [sum(int(r[s + "_tcp_" + k]) for r in rows
                          for s in ("client", "server"))
                      for k in ("fabric_dropped", "retrans")]
            print(case, name, *(f"{m:.3f}" for m in measurements),
                  "/".join(map(str, peaks)) if name != "0.5" else "-", *totals)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("files", type=Path, nargs="+")
    for filename in parser.parse_args().files:
        summarize(filename)
