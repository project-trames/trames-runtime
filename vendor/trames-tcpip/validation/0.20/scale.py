#!/usr/bin/env python3
"""Run or check the paired Linux connection-scale measurements."""
import argparse
import csv
from itertools import product
from pathlib import Path
from statistics import median
import subprocess

SIZES = (10_000, 25_000, 50_000, 100_000)
MODES = ("forward", "listen")
BUILDS = ("0.19", "0.20")
METRICS = ("setup_us", "lookup_ns", "message_ns", "rss_delta_kib", "remove_us")
FIELDS = ("round", "pairs", "mode", "version", "tcp", "slot", *METRICS)
ROUNDS = 8


def sample(binary, pairs, mode):
    result = subprocess.run([binary, str(pairs), "256", mode], check=True, timeout=60,
                            text=True, stdout=subprocess.PIPE)
    setup, removed = result.stdout.splitlines()
    data = dict(item.split("=", 1) for item in setup.split() + removed.split())
    if (int(data["pairs"]) != pairs or data["queued"] != str(mode == "listen").lower()
            or int(data["active"]) != 64 or int(data["rounds"]) != 256
            or int(data["removed"]) != 2 * pairs or data["stale_handle_rejected"] != "true"):
        raise ValueError(result.stdout)
    return [int(data[key]) for key in FIELDS[4:]]


def record(output, binaries):
    with output.open("x") as f:
        w = csv.writer(f, lineterminator="\n")
        w.writerow(FIELDS)
        for i in range(ROUNDS):
            order = list(zip(BUILDS, binaries))
            if i % 2:
                order.reverse()
            for pairs in SIZES:
                for mode in (MODES[::-1] if i % 4 >= 2 else MODES):
                    for version, binary in order:
                        w.writerow((i + 1, pairs, mode, version, *sample(binary, pairs, mode)))
                        f.flush()


def summarize(path):
    groups = {k: [] for k in product(SIZES, MODES, BUILDS)}
    with path.open() as f:
        reader = csv.DictReader(f)
        if tuple(reader.fieldnames) != FIELDS:
            raise ValueError("unexpected header")
        for row in reader:
            if any(int(row[k]) <= 0 for k in FIELDS[4:]):
                raise ValueError(row)
            groups[int(row["pairs"]), row["mode"], row["version"]].append(row)
    print("pairs mode version", *METRICS)
    for key, rows in groups.items():
        if sorted(int(r["round"]) for r in rows) != list(range(1, ROUNDS + 1)):
            raise ValueError(f"incomplete or duplicate measurements for {key}")
        print(*key, *(median(int(r[k]) for r in rows) for k in METRICS))


if __name__ == "__main__":
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("csv", type=Path)
    p.add_argument("--run", nargs=2, type=Path, metavar=("BASE", "CANDIDATE"))
    args = p.parse_args()
    if args.run:
        record(args.csv, [b.resolve() for b in args.run])
    summarize(args.csv)
