#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Verify timed sleeps, futex completion and idle interrupts."""
import argparse
from pathlib import Path
import re
import struct
import subprocess
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent))
from memory import invoke


def check(data):
    s, n, end_s, end_n, s2, n2, end_s2, end_n2, woke = struct.unpack('<9Q', data)
    second = (end_s2 - s2) * 1_000_000_000 + end_n2 - n2
    duration = (end_s - s) * 1_000_000_000 + end_n - n
    if duration < 6_000_000 or second < 50_000_000 or woke > 1:
        raise ValueError('early return')
    return duration, second, woke


def exercise(runner, source):
    result = invoke(runner, source, 0x4d350000)
    duration, second, woke = check(bytes.fromhex(re.findall(r'^OUTPUT ([0-9a-f]+)$', result, re.M)[0]))
    halts, hz = map(int, re.findall(r'^IDLE (\d+) (\d+)$', result, re.M)[0])
    ns = int(re.findall(r'^CLOCK (\d+) ', result, re.M)[0])
    print(source, hz, halts, duration, second, woke, ns, flush=True)
    if not hz or halts < 2 or duration + second > ns * 1.01:
        raise ValueError('unexpected clock or idle state')
    if re.search(r'^REMOTE ', result, re.M):
        starts, calls, forwarded, faults = map(int, re.search(r'^REMOTE (.*)$', result, re.M)[1].split())
        waits, wakes, expired, early, peer, peer_wakes = map(
            int, re.search(r'^FUTEX (.*)$', result, re.M)[1].split())
        if ((starts, calls, forwarded, faults) != (3 + woke, 6, 1, 0)
                or peer != 1 + woke or peer_wakes or expired != 5 or early > woke
                or waits + peer != wakes + expired):
            raise ValueError(f'unexpected timed migration: {result}')
    return woke


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--native', type=Path)
    parser.add_argument('runner', type=Path)
    parser.add_argument('images', nargs='+', type=Path)
    args = parser.parse_args()
    if args.native:
        print('native', check(subprocess.check_output([args.native.resolve()], timeout=8)), flush=True)
    for image in args.images:
        if not sum(exercise(args.runner.resolve(), image) for _ in range(5)):
            raise ValueError('no timed waiter was selected for early wake')
