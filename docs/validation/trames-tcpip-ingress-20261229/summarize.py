#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Check the paired records, then report per-build medians and TUN drops."""
from collections import defaultdict
import csv
import json
from math import isclose
from pathlib import Path
from statistics import median
import sys


def bbr_windows(row):
    """BBR group share over consecutive non-overlapping twelve-second intervals."""
    counts = row["samples"]
    shares = []
    for start in range(0, len(counts)-1, 12):
        delta = [b-a for a, b in zip(counts[start], counts[start+12])]
        bbr = delta[::2] if row["first"] == "Bbr" else delta[1::2]
        shares.append(100 * sum(bbr) / sum(delta))
    return shares


def measurements(row):
    if "slot_ms" in row:
        seconds = len(row["samples"]) - 1
        assert row["sent"] == row["received"] and seconds in (12, 120)
        start, end = row["samples"][0], row["samples"][-1]
        rates = [(b-a) / (seconds * 125_000) for a, b in zip(start, end)]
        assert rates == row["Mbps"] and len(rates) == 4 and min(rates) > 0
        jain = sum(rates)**2 / (len(rates) * sum(x*x for x in rates))
        assert isclose(jain, row["jain"])
        bbr = sum(rates[::2] if row["first"] == "Bbr" else rates[1::2])
        assert sum(row["injected"]) == 0
        tail = [b-a for a, b in zip(row["samples"][-4], end)]
        tail_jain = sum(tail)**2 / (len(tail) * sum(x*x for x in tail))
        tail_bbr = sum(tail[::2] if row["first"] == "Bbr" else tail[1::2])
        return (row["slot_ms"], row["first"], seconds), dict(
            Mbps=sum(rates), bbr_Mbps=bbr, linux_Mbps=sum(rates)-bbr, jain=jain,
            tail_jain=tail_jain, tail_bbr_pct=100 * tail_bbr / sum(tail),
            drops=sum(row["drops"]), lag_us=row["max_sample_lag_us"])
    size, seconds = int(row["bytes"]), float(row["seconds"])
    assert size > 0 and seconds > 0
    if "gbps" in row:
        assert row["status"] == "ok"
        assert isclose(size * 8e-9 / seconds, float(row["gbps"]), rel_tol=1e-5)
        values = dict(Gbps=float(row["gbps"]))
        if row["streams"] == "4":
            counts = [int(row[f"flow{i}_bytes"]) for i in range(1, 5)]
            assert sum(counts) == size and min(counts) > 0
            values.update(jain=size**2 / (4 * sum(x*x for x in counts)),
                          slowest_Gbps=min(counts) * 8e-9 / seconds)
        return (row["case"], row["streams"]), values
    values = dict(GBps=size / seconds / 1e9, cpu_per_GB=float(row["cpu_s"]) * 1e9 / size)
    if ":download:" in row["case"]:
        flows = int(row["case"].split(":")[-1])
        assert size == flows * (512 * 1024**2 + 17) and int(row["dropped"]) == 0
        assert (int(row["offloaded_payload"]) > 0) == (row["version"] == "after")
    if ":mixed:" in row["case"]:
        assert int(row["echoes"]) > 0
        values.update(p50_us=float(row["p50_us"]), p99_us=float(row["p99_us"]))
    if row.get("tcp_tx"):
        values.update({k: int(row[k]) for k in ("tcp_tx", "tcp_retrans", "fabric_drops", "queue_drops")})
    return (row["case"],), values


def summarize(path):
    groups = defaultdict(lambda: defaultdict(dict))
    tun = path.suffix == ".jsonl"
    versions = ("0.13", "0.14") if tun else ("before", "after")
    with path.open() as f:
        for row in (map(json.loads, f) if tun else csv.DictReader(f)):
            case, fields = measurements(row)
            if tun and len(row["samples"]) == 121:
                shares = " ".join(f"{v:.1f}" for v in bbr_windows(row))
                print("12s BBR %", row["pair"], row["version"], shares)
            pair = groups[case][int(row["pair"])]
            assert row["version"] in versions and row["version"] not in pair
            pair[row["version"]] = (int(row["order"]), fields)
    print(path.name, *versions)
    assert groups
    for case, pairs in groups.items():
        assert sorted(pairs) == list(range(1, len(pairs)+1))
        for pair in pairs.values():
            assert set(pair) == set(versions)
            assert {v[0] for v in pair.values()} == {1, 2}
        summary = []
        for field in pairs[1][versions[0]][1]:
            totals = ("drops", "tcp_tx", "tcp_retrans", "fabric_drops", "queue_drops")
            op = sum if field in totals else max if field == "lag_us" else median
            a, b = [op(p[v][1][field] for p in pairs.values()) for v in versions]
            summary.append(f"{field}={a:.3f}/{b:.3f}")
        print(*case, "pairs", len(pairs), *summary)
        if len(pairs) >= 12:
            old, new = versions
            for key in ("GBps", "p99_us"):
                if key in pairs[1][old][1]:
                    delta = [p[new][1][key] / p[old][1][key] - 1 for p in pairs.values()]
                    print(f"  {key} paired change {median(delta):+.1%}, "
                          f"range {min(delta):+.1%} to {max(delta):+.1%}")


if __name__ == "__main__":
    files = list(map(Path, sys.argv[1:])) or [Path(__file__).with_name(f) for f in (
        "mac-pairs.csv", "linux-pairs.csv", "guest.csv", "linux-share.jsonl", "linux-long.jsonl", "linux-repeat.csv")]
    for path in files:
        summarize(path)
