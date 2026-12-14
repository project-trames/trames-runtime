#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Force cross-CPU futex delivery, reusing the same task slot on every wave."""
import argparse
from pathlib import Path
import math
import re
import struct
import subprocess
import tempfile


def samples(data, rounds, waves):
    if len(data) != 3848 or struct.unpack_from('<II', data) != (rounds, waves):
        raise ValueError('unexpected handoff output')
    for offset in (8, 1928):
        values = struct.unpack_from('<240Q', data, offset)
        count = min(240, rounds)
        if not all(values[:count]) or any(values[count:]):
            raise ValueError('missing or excess latency samples')
        yield values[:count]


def check(runner, path, rounds, waves, latency, owner=None):
    result = subprocess.run([runner, path], capture_output=True, text=True, timeout=10)
    output = result.stdout

    def row(name):
        return tuple(map(int, re.search(rf'^{name} (.*)$', output, re.M)[1].split()))

    if result.returncode or re.findall(r'result=(0x\w+)', output) != ['0x4d350100', '0x4d350000']:
        raise ValueError(f'{path} {rounds} {waves}: {result.returncode} {output[-800:]} {result.stderr[-300:]}')
    entries = list(map(int, re.findall(r'^(?:KVM_RUN|WHvRunVirtualProcessor)=(\d+) ', output, re.M)))
    if entries != [1 + (owner == cpu) for cpu in (1, 0)]:
        raise ValueError(f'unexpected vCPU entries: {entries}')
    if owner is not None:
        i = 2 * (1 - owner)
        delay, halts = row('CONTENDED')[i:i+2]
        if delay < 10_000_000 or not halts:
            raise ValueError(f'no sustained peer contention: {owner} {delay} {halts}')
        print('paused', owner, delay, halts, flush=True)
    n = waves * rounds
    starts, calls, forwarded, faults = row('REMOTE')
    waits, wakes, expired, early, peer_waits, peer_wakes = row('FUTEX')
    # The join can observe an already cleared TID or take one extra wake.
    # Every child exit transfers once. Every successful wait resumes on CPU 1.
    if (starts != waves + n or calls < 2 * (n + waves) or forwarded != waves or faults
            or waits != wakes or not n <= waits <= n + waves or expired or early > n
            or (peer_waits, peer_wakes) != (n, n)):
        raise ValueError(f'unexpected handoff counters: {output}')
    allocated, freed, peak = row('HEAP')
    if allocated != freed:
        raise ValueError('unbalanced allocations')
    ns, ticks = row('CLOCK')
    data = bytes.fromhex(re.search(r'^OUTPUT (.*)$', output, re.M)[1])
    for dest, values in zip(latency, samples(data, rounds, waves)):
        if not ns or not ticks or max(values) >= ticks:
            raise ValueError('check cross-CPU TSC')
        if rounds == 512:
            dest.extend(t * ns / ticks for t in values)
    print(rounds, waves, starts, forwarded, waits, peer_waits, peer_wakes, early, ns, flush=True)
    return allocated, peak


def exercise(runner, source):
    ram = bytearray(source.read_bytes())
    token = b'M5futex!' + struct.pack('<II', 64, 8)
    if ram.count(token) != 1 or struct.unpack_from('<Q', ram, 0x11f048)[0] != 256:
        raise ValueError('expected --smp --handoff image')
    offset = ram.index(token) + 8
    struct.pack_into('<Q', ram, 0x11f048, 1)
    print(source, flush=True)
    with tempfile.TemporaryDirectory() as directory:
        path = Path(directory) / 'handoff.ram'
        heaps = set()
        latency = ([], [])
        if struct.unpack_from('<Q', ram, 0x11f060)[0]:
            for owner in (0, 1) * 3:
                struct.pack_into('<Q', ram, 0x11f060, owner + 1)
                path.write_bytes(ram)
                check(runner, path, 64, 8, latency, owner)
            return
        for rounds, waves in [(1, 128), (64, 8), (512, 8), (512, 8), (512, 8)]:
            struct.pack_into('<II', ram, offset, rounds, waves)
            path.write_bytes(ram)
            heaps.add(check(runner, path, rounds, waves, latency))
        for cpu, values in enumerate(latency):
            values.sort()
            print('resume', cpu, len(values), *(round(values[math.ceil(p * len(values)) - 1])
                                                for p in (.50, .95, .99)), flush=True)
        if len(heaps) != 1:
            raise ValueError('heap usage changed with handoff count')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--native', type=Path)
    parser.add_argument('runner', type=Path)
    parser.add_argument('images', nargs='+', type=Path)
    args = parser.parse_args()
    if args.native:
        list(samples(subprocess.check_output([args.native.resolve()], timeout=10), 64, 8))
        print('native passed', flush=True)
    for image in args.images:
        exercise(args.runner.resolve(), image)
