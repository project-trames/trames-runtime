#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Summarize destination grants from Linux strace -ff of anon-copy 1."""
import csv
from itertools import groupby
from pathlib import Path
import re
import sys

if not __debug__:
    raise SystemExit("Run without -O so that the checks are enabled.")

arena = 1 << 34
guard = 65536
dest = 66 << 20
length = 48 << 20
page = 4096
addr = r"(0x[0-9a-f]+)"
reservation = re.compile(rf"mmap\(NULL, {2*arena+2*guard}, PROT_NONE, .*?\)\s+= {addr}")
fault = re.compile(rf"--- SIGSEGV .*si_code=SEGV_ACCERR, si_addr={addr}")
remap = re.compile(rf"mremap\(0x[0-9a-f]+, 0, (\d+), MREMAP_MAYMOVE\|MREMAP_FIXED, {addr}\)\s+= (\S+)")
protect = re.compile(rf"mprotect\({addr}, (\d+), PROT_READ\|PROT_WRITE\)\s+= (\S+)")
advice = re.compile(rf"madvise\({addr}, (\d+), MADV_HUGEPAGE\)\s+= (\S+)")


def collect(directory):
    # Multiple trials may reuse an arena address. Treat each worker separately.
    traces = [f.read_text() for f in directory.glob("task.*")]
    bases = {(int(a, 16) + guard + arena - 1) & -arena for s in traces for a in reservation.findall(s)}
    assert bases

    def relative(raw):
        n = int(raw, 16)
        if (n & -arena) in bases and dest <= n % arena < dest + length:
            return n % arena - dest
        return None

    groups = {1: [], 6: []}
    for trace in traces:
        faults, grants, huge = [], [], []
        for line in trace.splitlines():
            if m := fault.match(line):
                if (at := relative(m[1])) is not None:
                    faults.append(at)
            elif m := remap.match(line):
                if (at := relative(m[2])) is not None:
                    assert m[3] == m[2]
                    grants.append((at, "mremap", int(m[1])))
            elif m := protect.match(line):
                if (at := relative(m[1])) is not None:
                    assert m[3] == "0"
                    grants.append((at, "mprotect", int(m[2])))
            elif m := advice.match(line):
                if (at := relative(m[1])) is not None:
                    assert m[3] == "0"
                    huge.append((at, int(m[2])))
        assert faults == [g[0] for g in grants]
        assert huge == [(at, n) for at, op, n in grants if op == "mprotect" and n == 2 << 20]
        if not grants:
            continue
        start = end = grants[0][0]
        for at, _, size in grants:
            assert at == end and size > 0 and size % page == 0
            end += size
        width = length // (end - start)
        assert end - start == length // width
        groups[width].append((start, grants))
    with (directory / "trials.csv").open() as source:
        stats = {int(r["threads"]): int(r["faults"]) for r in csv.DictReader(source)}
    for width, workers in groups.items():
        assert sorted(start for start, _ in workers) == list(range(0, length, length // width))
        assert sum(len(grants) for _, grants in workers) == stats[width]
        for _, grants in sorted(workers):
            for (op, size), run in groupby(grants, key=lambda g: g[1:]):
                data = list(run)
                yield width, data[0][0] // page, op, size // page, len(data)


if __name__ == "__main__":
    base = Path(sys.argv[1])
    out = csv.writer(sys.stdout, lineterminator="\n")
    out.writerow(["stage", "threads", "start_page", "call", "pages_per_call", "count"])
    for name in ("rx2", "mirror"):
        for group in collect(base / ("trace-" + name)):
            out.writerow([name, *group])
