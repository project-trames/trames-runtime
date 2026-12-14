#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Race timeout and explicit wake in both directions with a shared deadline."""
import argparse
from pathlib import Path
import re
import struct
import subprocess
import tempfile


def counts(data):
    expired, woke, peer_expired, peer_woke = struct.unpack('<4I', data)
    if (expired + woke != 128 or peer_expired + peer_woke != 128
            or min(expired, peer_expired) < 32 or not min(woke, peer_woke)):
        raise ValueError('missing timeout or wake')
    return expired, woke, peer_expired, peer_woke


def check(runner, path):
    result = subprocess.run([runner, path], capture_output=True, text=True, timeout=8)
    s = result.stdout
    if (result.returncode or re.findall(r'result=(0x\w+)', s) != ['0x4d350100', '0x4d350000']
            or re.findall(r'^(?:KVM_RUN|WHvRunVirtualProcessor)=(\d+) ', s, re.M) != ['1', '1']):
        raise ValueError(f'{path} {result.returncode} {s[-800:]} {result.stderr[-300:]}')

    def row(name):
        return tuple(map(int, re.search(rf'^{name} (.*)$', s, re.M)[1].split()))

    outcomes = counts(bytes.fromhex(re.search(r'^OUTPUT (.*)$', s, re.M)[1]))
    expired, woke, peer_expired, peer_woke = outcomes
    waits, wakes, timeouts, early, remote_waits, remote_wakes = row('FUTEX')
    starts, calls, forwarded, faults = row('REMOTE')
    # Only the parent's final clear-TID join can add a wait. The secondary
    # resumes after every wait and at most 64 absolute sleeps. An expired
    # clock_nanosleep can complete without relinquishing the processor.
    if (waits not in (128, 129) or wakes != peer_woke + waits - 128
            or timeouts != expired + peer_expired or early > peer_woke
            or remote_waits != 128 or remote_wakes != woke
            or not 129 <= starts <= 193 or calls < 384 or forwarded != 1 or faults):
        raise ValueError(f'inconsistent completions: {s}')
    allocated, released, _ = row('HEAP')
    ticks, fired = row('TIMER')[1:]
    if allocated != released or not fired or not row('IDLE')[0]:
        raise ValueError('unbalanced heap, no timer or no idle')
    print(*outcomes, starts, early, fired, ticks, row('CLOCK')[0], flush=True)


def exercise(runner, source):
    ram = bytearray(source.read_bytes())
    if struct.unpack_from('<Q', ram, 0x11f048)[0] != 256:
        raise ValueError('requires --smp --deadlines')
    struct.pack_into('<Q', ram, 0x11f048, 1)
    print(source, flush=True)
    with tempfile.TemporaryDirectory() as directory:
        path = Path(directory) / 'deadlines.ram'
        for cooperative in (0, 1, 0, 1, 0):
            struct.pack_into('<Q', ram, 0x11f030, cooperative)
            path.write_bytes(ram)
            check(runner, path)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--native', type=Path)
    parser.add_argument('runner', type=Path)
    parser.add_argument('images', nargs='+', type=Path)
    args = parser.parse_args()
    if args.native:
        print('native', *counts(subprocess.check_output([args.native.resolve()], timeout=8)), flush=True)
    for image in args.images:
        exercise(args.runner.resolve(), image)
