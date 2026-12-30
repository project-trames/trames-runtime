#!/usr/bin/env python3
"""Check the distributed TCP recovery runs and compare matched counter groups."""
import argparse
import csv
from itertools import product
from pathlib import Path
import re

HOSTS = (("Linux", 0, 8), ("Windows", 8, 16), ("macOS", 16, 32))
CROSS = (("Linux", 24, 32), ("Windows", 0, 8), ("Windows", 16, 24), ("macOS", 8, 16))
BLOCK = 32_768
FIELDS = ("host", "start", "sack", "tick_us", "automatic", "cases", "p50_ticks",
          "p95_ticks", "p99_ticks", "max_ticks", "retransmissions")
ROW = re.compile(r"sack=(\d) cases=(\d+) tick=(\d+)us ticks_to_idle p50=(\d+) "
                 r"p95=(\d+) p99=(\d+) max=(\d+) retrans=(\d+) automatic=(true|false)")


def collect(output, directories, plan):
    sources = dict(zip((host for host, _, _ in HOSTS), directories))
    with output.open("x") as out:
        writer = csv.writer(out, lineterminator="\n")
        writer.writerow(FIELDS)
        for host, start, end in plan:
            folder = sources[host]
            for block in range(start, end):
                seed = block * BLOCK
                path = folder / f"seed-{seed}.log"
                log = path.read_text()
                if log.count("test result: ok. 4 passed; 0 failed;") != 1:
                    raise ValueError(f"missing passing result in {path}")
                for sack, n, tick, p50, p95, p99, maximum, retrans, auto in sorted(ROW.findall(log)):
                    writer.writerow((host, seed, sack, tick, auto, n, p50, p95, p99, maximum, retrans))


def verify(path, plan):
    expected = {(host, block * BLOCK, sack, tick, automatic)
                for host, lo, hi in plan
                for block, sack, tick, automatic in
                product(range(lo, hi), (0, 1), (1, 1000), ("false", "true"))}
    with path.open() as f:
        reader = csv.DictReader(f)
        if tuple(reader.fieldnames) != FIELDS:
            raise ValueError("wrong header")
        rows = list(reader)
    for r in rows:
        key = (r["host"], int(r["start"]), int(r["sack"]), int(r["tick_us"]), r["automatic"])
        if (key not in expected or int(r["cases"]) != BLOCK // 2
                or not 0 < int(r["p50_ticks"]) <= int(r["p95_ticks"])
                <= int(r["p99_ticks"]) <= int(r["max_ticks"])
                or int(r["retransmissions"]) <= 0):
            raise ValueError(r)
        expected.remove(key)
    if expected:
        raise ValueError(f"missing {len(expected)} groups")
    for host, _, _ in HOSTS:
        group = [r for r in rows if r["host"] == host]
        print(host, sum(int(r["cases"]) for r in group), "cases,",
              sum(int(r["retransmissions"]) for r in group), "retransmitted segments")
    print(sum(int(r["cases"]) for r in rows), "cases verified")
    return {tuple(r[k] for k in FIELDS[1:5]): tuple(r[k] for k in FIELDS[5:]) for r in rows}


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("csv", type=Path)
    parser.add_argument("--collect", nargs=3, type=Path, metavar=("LINUX", "WINDOWS", "MACOS"))
    parser.add_argument("--baseline", type=Path, help="use the second host assignment and compare with 0.19")
    args = parser.parse_args()
    plan = CROSS if args.baseline else HOSTS
    if args.collect:
        collect(args.csv, args.collect, plan)
    current = verify(args.csv, plan)
    if args.baseline:
        baseline = verify(args.baseline, HOSTS)
        if baseline != current:
            raise ValueError(f"changed groups: {[k for k, v in baseline.items() if current.get(k) != v]}")
        print(len(current), "matched groups with identical statistics")
