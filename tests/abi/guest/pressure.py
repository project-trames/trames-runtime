#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Hold sparse frames past a reclaim deadline and check independent slot reuse."""
import argparse
from pathlib import Path
import re
import struct
import subprocess
import tempfile


def check(runner, image, mode, waves):
    result = subprocess.run([runner, image], capture_output=True, text=True, timeout=8)
    out = result.stdout

    def row(name):
        match = re.search(rf'^{name} (.*)$', out, re.M)
        if not match:
            raise ValueError(f'missing {name}: {result.returncode} {out[-1000:]} {result.stderr[-250:]}')
        return tuple(map(int, match[1].split()))

    done = waves if mode != 8 else 0
    keep = {5: 4, 6: 2}.get(mode, 0)
    grants = 2 if mode == 8 else keep + (4 - keep) * waves
    returns = grants - keep
    requests = grants + returns + int(mode == 8)
    peak, active, first, current, missed = row('PRESSURE')
    if (result.returncode or re.findall(r'result=(0x\w+)', out) != ['0x4d350100', '0x4d350000']
            or re.findall(r'^(?:KVM_RUN|WHvRunVirtualProcessor)=(\d+) ', out, re.M) != ['1', str(requests + 1)]
            or row('EXTENT') != (requests, grants, returns)
            or re.findall(r'^OUTPUT (.*)$', out, re.M) != [struct.pack('<I', done).hex()]
            or peak != (2 if mode == 8 else 4) or bin(active).count('1') != keep
            or (returns and first != (3 if mode >= 9 else 1))):
        raise ValueError(f'{mode} {waves}: {result.returncode} {out[-1000:]} {result.stderr[-250:]}')
    # A stale, more generous command must not replace serial 2. A report
    # contains {serial, live mask, occupied frame count}, sampled at boot.
    sample = (2 << 32) | (active << 16) if mode in (5, 6, 7) else 0
    latency = 0
    if mode >= 9:
        sample = 3 << 32
        path, latency = row('RECALL')
        # The provider issues recall after 25 ms. The next guest timer
        # or explicit yield is at 150 ms. Suppress the interrupt for the
        # last two runs to detect accidental progress from those events.
        if path != 1 + (mode - 9) % 2 or latency <= 0 or (latency < 75000000) != (mode < 11):
            raise ValueError(f'wrong delivery path or delayed interrupt: {out}')
    late = (2 << 32) | (5 << 16) | 2 if mode == 7 else 0
    allocated, released, _ = row('HEAP')
    if (sample != current or late != missed or allocated != released
            or (mode == 7 and row('TIMER')[2] < 2)):
        raise ValueError(f'bad pressure completion: {out}')
    print(mode, done, requests, grants, returns, active, missed, latency, row('CLOCK')[0], flush=True)


def exercise(runner, source):
    ram = bytearray(source.read_bytes())
    token = b'M5ranges' + struct.pack('<II', 16, 0)
    if ram.count(token) != 1 or struct.unpack_from('<Q', ram, 0x11f070)[0] != 4:
        raise ValueError('requires --smp --pressure')
    offset = ram.index(token) + 8
    print(source, flush=True)
    struct.pack_into('<Q', ram, 0x11f030, 1)
    struct.pack_into('<Q', ram, 0x11f048, 1)
    with tempfile.TemporaryDirectory() as directory:
        image = Path(directory) / 'pressure.ram'
        for mode, waves in [(1, 1), (1, 32), (5, 32), (6, 32), (7, 1), (8, 1), (9, 1), (10, 1), (11, 1), (12, 1)]:
            struct.pack_into('<Q', ram, 0x11f068, mode)
            struct.pack_into('<II', ram, offset, waves, {7: 1, 9: 2, 10: 3, 11: 2, 12: 3}.get(mode, 0))
            image.write_bytes(ram)
            check(runner, image, mode, waves)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--native', type=Path)
    parser.add_argument('runner', type=Path)
    parser.add_argument('images', nargs='+', type=Path)
    args = parser.parse_args()
    if args.native:
        if subprocess.check_output([args.native.resolve()], timeout=8) != struct.pack('<I', 16):
            raise ValueError('unexpected native output')
        print('native passed', flush=True)
    for image in args.images:
        exercise(args.runner.resolve(), image)
