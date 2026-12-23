#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Compare first write, repeat write and a second mapping on 4 KiB Linux.

Run as a plain Python script with assertions enabled. No files are persisted.
Each row holds a stage, page count, wall-clock start/end in ns for alignment
with monitor samples, and the process minor fault delta (unused for unmap).
Pass --read-alias to measure a third writable alias on an already populated
file. Its read, reread and first write report separate fault deltas. Verify
Guest faults via the monitor when ru_minflt is unavailable.
The unmap interval includes Python mmap.close and its own descriptor handling.
"""
import os
import mmap
import time
import json
import resource
import sys

rows = []


def touch(m, n, tag, value):
    time.sleep(.075)
    f0 = resource.getrusage(resource.RUSAGE_SELF).ru_minflt
    begin = time.time_ns()
    if value is None:
        total = sum(m[i] for i in range(0, n, 4096))
    else:
        for i in range(0, n, 4096):
            m[i] = value
    end = time.time_ns()
    f1 = resource.getrusage(resource.RUSAGE_SELF).ru_minflt
    if value is None:
        assert total == 18 * (n // 4096)
    else:
        assert m[0] == value and m[n - 4096] == value
    rows.append([tag, n // 4096, begin, end, f1 - f0])
    time.sleep(.075)


def unmap(m, n, tag):
    t = time.time_ns()
    m.close()
    rows.append([tag, n // 4096, t, time.time_ns(), 0])
    time.sleep(.075)


for n in (8 << 20, 100 << 20, 100 << 20):
    for shared in (False, True):
        if shared:
            fd = os.memfd_create('bench', os.MFD_CLOEXEC)
            os.ftruncate(fd, n)
            m = mmap.mmap(fd, n, flags=mmap.MAP_SHARED, prot=mmap.PROT_READ | mmap.PROT_WRITE)
        else:
            m = mmap.mmap(-1, n, flags=mmap.MAP_PRIVATE | mmap.MAP_ANONYMOUS,
                          prot=mmap.PROT_READ | mmap.PROT_WRITE)
        tag = 'memfd' if shared else 'anon'
        touch(m, n, tag + '-first', 13)
        touch(m, n, tag + '-again', 14)
        if shared:
            # Retain the first mapping so the physical pages are already live.
            alias = mmap.mmap(fd, n, flags=mmap.MAP_SHARED, prot=mmap.PROT_READ | mmap.PROT_WRITE)
            touch(alias, n, 'alias-first', 17)
            touch(alias, n, 'alias-again', 18)
            assert m[0] == 18 and m[n - 4096] == 18
            if "--read-alias" in sys.argv[1:]:
                third = mmap.mmap(fd, n, flags=mmap.MAP_SHARED,
                                  prot=mmap.PROT_READ | mmap.PROT_WRITE)
                touch(third, n, "alias-read", None)
                touch(third, n, "alias-reread", None)
                touch(third, n, "alias-promote", 19)
                assert all(m[i] == alias[i] == 19 for i in range(0, n, 4096))
                unmap(third, n, "alias-third-unmap")
            unmap(alias, n, 'alias-unmap')
        unmap(m, n, tag + '-unmap')
        if shared:
            os.close(fd)
print(json.dumps(dict(valid=True, rows=rows)), flush=True)
