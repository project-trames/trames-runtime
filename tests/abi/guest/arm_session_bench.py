#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Compare Session CPU counts using checked Alpine output and monitor elapsed time."""
import argparse
from pathlib import Path
import re
import statistics
import struct
import tempfile

from arm_session import launch, pack
from arm_session_check import alpine, check, ENV


def measure(directory, kernels, monitor, data, expected, samples):
    images = {}
    for kernel in kernels:
        image = pack(kernel, data)
        count, = struct.unpack_from('<Q', image, 0x100000 + 128)
        if not count or count in images:
            raise ValueError('provide distinct CPU counts')
        images[count] = directory / f'{count}.ram'
        images[count].write_bytes(image)
    results = {count: [] for count in images}
    keys = sorted(images)
    for i in range(samples + 1):
        offset = i % len(keys)
        order = keys[offset:] + keys[:offset]
        if i % 2:
            order.reverse()
        for count in order:
            line = check(monitor, images[count], expected)
            elapsed = int(re.search(r'\bns=(\d+)', line)[1])
            if i:  # one warm-up per topology, still checked
                results[count].append(elapsed / 1e6)
    return results


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('rootfs', type=Path)
    parser.add_argument('--amd64', action='store_true')
    parser.add_argument('--monitor', type=Path, required=True)
    parser.add_argument('--kernel', type=Path, action='append', required=True)
    parser.add_argument('--samples', type=int, default=9)
    args = parser.parse_args()
    if args.samples < 1:
        parser.error('samples must be positive')
    root, cases = alpine(args.rootfs, args.amd64)
    script = ('f() { i=0; while [ $i -lt 80000 ]; do i=$((i+1)); done; echo $i; }; '
              'f & f & f & f & wait')
    cases.append(('four', ['/bin/sh', '-c', script], b'', b'80000\n' * 4, b'', 0))
    with tempfile.TemporaryDirectory() as tmp:
        for name, argv, stdin, stdout, stderr, code in cases:
            if name not in ('pipe', 'preempt', 'four'):
                continue
            data = launch(root, argv, [f'{k}={v}' for k, v in ENV.items()], stdin)
            results = measure(Path(tmp), args.kernel, args.monitor.resolve(), data,
                              (stdout, stderr, code), args.samples)
            for count, times in sorted(results.items()):
                print(name, count, f'median_ms={statistics.median(times):.3f}', times, flush=True)


if __name__ == '__main__':
    main()
