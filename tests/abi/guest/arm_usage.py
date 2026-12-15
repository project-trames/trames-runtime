#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Compare CPU, wait and memory counters with Linux and audit private store transfers."""
import argparse
from pathlib import Path
import re
import statistics
import struct
import subprocess
import tempfile

from arm_debian import LD, bundle, check, run, userspace


def benchmark(args, volume, folder):
    samples = {image: [] for image in args.images}
    path = folder / 'bench.ram'
    for cycle in range(4):
        order = args.images if cycle % 2 == 0 else reversed(args.images)
        for image in order:
            path.write_bytes(bundle(image, volume, ['/bin/probe', 'benchmark'], b''))
            report = subprocess.check_output([args.runner, path, '--exec'], text=True, timeout=15)
            if ('RESULT 0x4d350000 1100' not in report or 'FAULT 0 0 0\n' not in report
                    or 'ENOSYS\n' not in report):
                raise ValueError(report[:500])
            raw = bytes.fromhex(re.search(r'^OUTPUT (.*)$', report, re.M)[1])
            # Discard the first batch in every fresh boot.
            samples[image].extend(ns / 100000 for ns in struct.unpack('<11q', raw)[1:])
    for image, values in samples.items():
        print(image, 'getpid ns/call (batch means) median', round(statistics.median(values), 2),
              'p95', round(statistics.quantiles(values, n=20)[18], 2))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--timing', action='store_true',
                        help='compare getpid batch means on dynamic images instead of checking usage')
    parser.add_argument('--native', action='store_true')
    parser.add_argument('runner', type=Path)
    parser.add_argument('root', type=Path)
    parser.add_argument('probe', type=Path)
    parser.add_argument('images', type=Path, nargs='+')
    args = parser.parse_args()
    volume = userspace(args.root, (), (LD, 'libc.so.6'), {'usr/bin/probe': args.probe.read_bytes()})
    cases = [(name, ['probe', name], b'', b'', 0) for name in
             ('errors', 'clocks', 'resident', 'wait', 'nested', 'failed-copy',
              'threads', 'image', 'proc', 'user-copy', 'stopped')]
    with tempfile.TemporaryDirectory() as tmp:
        if args.timing:
            return benchmark(args, volume, Path(tmp))
        if args.native:
            check(args, Path(tmp), volume, cases)
        for image in args.images:
            print(image, flush=True)
            check(args, Path(tmp), volume, cases, image)
            with tempfile.TemporaryDirectory(dir=tmp) as directory:
                store = (Path(directory) / 'disk', str(8 << 20))
                for name in ('Write', 'Read'):
                    ram = bundle(image, volume, ['/bin/probe', name], b'')
                    report = run(args.runner, Path(tmp) / 'store.ram', ram, b'', 0x4d350000, store)
                    print(name, *report, flush=True)


if __name__ == '__main__':
    main()
