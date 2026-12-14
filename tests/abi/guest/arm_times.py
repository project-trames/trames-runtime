#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Nanosecond timestamps, descriptor and path selection, and v4 disk reopen."""
import argparse
from pathlib import Path
import subprocess
import tempfile

from arm_debian import LD, LIB, bundle, run, userspace

CASES = {'b': 'basic', 'e': 'errors', 'l': 'links', 'a': 'aliases', 'n': 'notify',
         'c': 'changes', 'p': 'permissions', 't': 'readonly', 'f': 'pipe',
         'w': 'save', 'r': 'restore'}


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
        for k in 'belancf':
            native(args, k)
    for image in args.images:
        print(image, flush=True)
        for scenario in (*'BELANCPtfbelancp', 'wr'):
            with tempfile.TemporaryDirectory() as tmp:
                path = Path(tmp)
                for k in scenario:
                    local = k.isupper() or k in 'tf'
                    name = ('local-' if local else 'volume-') + CASES[k.lower()]
                    print('running', name, flush=True)
                    ram = bundle(image, archive, ['/bin/probe', k], b'')
                    reads = [] if k == 'r' else None
                    directory = []
                    result = run(args.runner, path / 'launch.ram', ram, b'', 0x4d350000,
                                 (path / 'disk', str(1024 * 1024)),
                                 '--store-audit' if reads is not None else '--store',
                                 directory=directory, reads=reads)
                    count, _, posted, completed = result[4:8]
                    if local != (count == 0) or posted != completed:
                        raise ValueError(f'{name}: unexpected storage traffic {result}')
                    # Only one mutation beyond cold metadata and data reads.
                    # A replayed edit must fail even if inotify coalesces it.
                    if reads is not None and (count != sum(directory) + 4 or len(set(reads)) != 3
                                              or sorted(pos for _, pos in reads) != [0, 0, 8192]):
                        raise ValueError(f'unexpected cold transfer {directory} {reads} {result}')
                    print(name, *result, flush=True)


if __name__ == '__main__':
    main()
