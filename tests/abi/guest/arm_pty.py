#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Compare PTYs with native Linux. Mount filesystems only inside the Guest."""
import argparse
from pathlib import Path
import tempfile

from arm_debian import LD, bundle, check, run, userspace

CASES = {
    'c': 'controls', 'r': 'records', 'p': 'packet', 'a': 'aliases', 'b': 'block',
    'g': 'signals', 'w': 'pressure',
    'j': 'session', 'd': 'dash', 't': 'paths', 'm': 'mounts', 'f': 'faults',
}
NATIVE = 'crpabjg'


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--native', action='store_true')
    parser.add_argument('runner', type=Path)
    parser.add_argument('root', type=Path)
    parser.add_argument('probe', type=Path)
    parser.add_argument('images', nargs='+', type=Path)
    args = parser.parse_args()
    archive = userspace(args.root, ('dash',), (LD, 'libc.so.6'),
                        {'usr/bin/probe': args.probe.read_bytes()}, directories=('run', 'proc'))
    if args.native:
        for k in NATIVE:
            with tempfile.TemporaryDirectory() as tmp:
                check(args, Path(tmp), archive, [(CASES[k], ['probe', k], b'', b'', 0)])
    for image in args.images:
        print(image, flush=True)
        for k, name in CASES.items():
            with tempfile.TemporaryDirectory() as tmp:
                path = Path(tmp)
                print('running', name, flush=True)
                ram = bundle(image, archive, ['/bin/probe', k, 'guest'], b'')
                result = run(args.runner, path / 'launch.ram', ram, b'', 0x4d350000,
                             (path / 'disk', str(8192)), '--store')
                count, _, posted, completed = result[4:8]
                if count or posted != completed:
                    raise ValueError(f'{name}: unexpected storage traffic {result}')
                print(name, *result, flush=True)


if __name__ == '__main__':
    main()
