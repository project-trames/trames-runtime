#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Extended attributes on RAM inodes, cgroup directories and persistent grants."""
import argparse
from pathlib import Path
import subprocess
import tempfile

from arm_debian import LD, LIB, bundle, run, userspace

CASES = {'b': 'basic', 'l': 'aliases', 'e': 'errors', 'a': 'at', 'i': 'notify',
         'p': 'permissions', 'v': 'large', 'g': 'group', 's': 'policy',
         'd': 'delayed', 'w': 'save', 'r': 'restore'}


def native(args, k):
    with tempfile.TemporaryDirectory() as tmp:
        (Path(tmp) / 'tmp').mkdir()
        lib = args.root.resolve() / LIB
        command = [str(lib / LD), '--inhibit-cache', '--library-path', str(lib),
                   str(args.probe.resolve()), k]
        completed = subprocess.run(command, cwd=tmp, capture_output=True, timeout=8)
        if completed.returncode or completed.stdout or completed.stderr:
            raise ValueError(f'native {CASES[k]}: {completed}')
        print('native', CASES[k], flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--native', action='store_true')
    parser.add_argument('runner', type=Path)
    parser.add_argument('root', type=Path)
    parser.add_argument('probe', type=Path)
    parser.add_argument('images', nargs='+', type=Path)
    args = parser.parse_args()
    archive = userspace(args.root, (), (LD, 'libc.so.6'),
                        {'usr/bin/probe': args.probe.read_bytes()}, directories=('a',))
    if args.native:
        for k in 'bleia':
            native(args, k)
    for image in args.images:
        print(image, flush=True)
        for scenario in (*'BLEAIPVgsbleaipd', 'wr'):
            with tempfile.TemporaryDirectory() as tmp:
                path = Path(tmp)
                for k in scenario:
                    local = k.isupper() or k in 'gs'
                    name = ('local-' if local else 'volume-') + CASES[k.lower()]
                    print('running', name, flush=True)
                    ram = bundle(image, archive, ['/bin/probe', k], b'')
                    result = run(args.runner, path / 'launch.ram', ram, b'', 0x4d350000,
                                 (path / 'disk', str(1024 * 1024)),
                                 '--store-delay' if k == 'd' else '--store')
                    count, _, posted, completed = result[4:8]
                    if local != (count == 0) or posted != completed:
                        raise ValueError(f'{name}: unexpected storage traffic {result}')
                    if k == 'd' and (count != 5 or posted != 5):
                        raise ValueError(f'repeated or lost transfer {result}')
                    print(name, *result, flush=True)


if __name__ == '__main__':
    main()
