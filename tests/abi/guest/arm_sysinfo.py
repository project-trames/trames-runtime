#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Guest sysinfo, proc snapshots, private frames, fork, shmem and cold copyout."""
import argparse
from pathlib import Path
import subprocess
import tempfile

from arm_debian import LD, LIB, bundle, run, userspace

CASES = {'b': 'abi', 'a': 'private', 't': 'tasks', 's': 'shared', 'c': 'archive', 'f': 'file-fork',
         'w': 'save', 'r': 'cold-output'}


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
                        {'usr/bin/probe': args.probe.read_bytes(), 'etc/cache-test': b'*' * 4096 + b'['}, directories=('a', 'b'))
    if args.native:
        native(args, 'b')
        native(args, 'f')
    for image in args.images:
        print(image, flush=True)
        for scenario in (*'batscf', 'wr'):
            with tempfile.TemporaryDirectory() as tmp:
                path = Path(tmp)
                for k in scenario:
                    local = k not in 'wr'
                    name = ('local-' if local else 'volume-') + CASES[k]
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
                    # MAP_PRIVATE copyout crosses two cold storage blocks.
                    if reads is not None and (count != sum(directory) + 2 or len(set(reads)) != 2
                                              or sorted(pos for _, pos in reads) != [0, 8192]):
                        raise ValueError(f'unexpected cold transfer {directory} {reads} {result}')
                    print(name, *result, flush=True)


if __name__ == '__main__':
    main()
