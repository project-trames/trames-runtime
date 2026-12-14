#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Compare identical Linux clone workloads on one and two guest CPUs."""
import argparse
from pathlib import Path
import re
import statistics
import struct
import subprocess
import tempfile


def spans(data):
    if len(data) != 1024:
        raise ValueError(f'expected 32 records, got {len(data)} bytes')
    overlap = []
    for start, end, peer, done in struct.iter_unpack('<4Q', data):
        if not (start < end and peer < done):
            raise ValueError('non-monotonic thread TSC')
        # Interleaved time slices also overlap. This is a wall interval,
        # never a measure of simultaneous execution or CPU utilization.
        overlap.append(max(0, min(end, done) - max(start, peer)) / min(end - start, done - peer))
    return sum(v > 0 for v in overlap), round(statistics.median(overlap)*100, 2)


def check(runner, path, count, *, cooperative=False):
    result = subprocess.run([runner, path], timeout=8, capture_output=True, text=True)
    s = result.stdout
    exits = ['0x4d350100'] * (count - 1) + ['0x4d350000']
    if result.returncode or re.findall(r'result=(0x\w+)', s) != exits:
        raise ValueError(f'{path}: rc={result.returncode} {s[-500:]} {result.stderr[-250:]}')
    if count == 2:
        # A full time slice can redistribute the second runnable frame
        # after the child's yield was forwarded. Each extra loan ends
        # in exactly one additional forwarded syscall. With two tasks
        # there is never pressure to interrupt an active secondary.
        requests, returns, loans = map(int, re.search(r'^BALANCE (.*)$', s, re.M)[1].split())
        remote = tuple(map(int, re.search(r'^REMOTE (.*)$', s, re.M)[1].split()))
        if (requests or returns or (cooperative and loans)
                or remote != (33 + loans, 97, 32 + loans, 0)):
            raise ValueError(f'unexpected task transfers: {s[-500:]}')
    if cooperative and not re.search(r'^TIMER \d+ 0 0$', s, re.M):
        raise ValueError('unexpected timer in cooperative run')
    alloc, free, _ = map(int, re.search(r'^HEAP (.*)$', s, re.M)[1].split())
    if alloc != free:
        raise ValueError('unbalanced guest allocations')
    data = bytes.fromhex(re.search(r'^OUTPUT (.*)$', s, re.M)[1])
    ns = int(re.search(r'^CLOCK (\d+) ', s, re.M)[1])
    idle = int(re.search(r'^IDLE (\d+) ', s, re.M)[1])
    print(count, ns, *spans(data), idle, flush=True)


def exercise(runner, source):
    ram = bytearray(source.read_bytes())
    if struct.unpack_from('<Q', ram, 0x11f048)[0] != 256:
        raise ValueError('requires --smp --parallel')
    print(source, flush=True)
    with tempfile.TemporaryDirectory() as directory:
        path = Path(directory) / 'guest.ram'
        for count in (1, 2, 2, 1, 1, 2):
            struct.pack_into('<Q', ram, 0x11f048, count - 1)
            path.write_bytes(ram)
            check(runner, path, count)
        # Without a timer the final parent loop can make progress only
        # if the other CPU really enters user mode and publishes ready.
        struct.pack_into('<Q', ram, 0x11f030, 1)
        path.write_bytes(ram)
        print('cooperative', end=' ', flush=True)
        check(runner, path, 2, cooperative=True)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--native', type=Path)
    parser.add_argument('runner', type=Path)
    parser.add_argument('images', nargs='+', type=Path)
    args = parser.parse_args()
    if args.native:
        print('native', *spans(subprocess.check_output([args.native.resolve()], timeout=8)))
    for image in args.images:
        exercise(args.runner.resolve(), image)
