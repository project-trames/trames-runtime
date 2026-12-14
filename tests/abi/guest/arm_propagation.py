#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Check mount propagation and isolation across views. Native tests require CAP_SYS_ADMIN."""
import argparse
from pathlib import Path
import subprocess
import tempfile

from arm_debian import LD, LIB, bundle, run, userspace

CASES = {
    'p': 'peers', 'b': 'busy', 'd': 'direction', 'c': 'chain', 's': 'subtree',
    'u': 'prune', 'r': 'recursive', 'a': 'rollback', 'm': 'moves', 't': 'stack',
    'n': 'nested', 'e': 'errors', 'i': 'inherited', 'v': 'transfer',
    'l': 'retain', 'h': 'reparent', 'o': 'detached', 'g': 'root', 'f': 'capacity',
}
DIRS = ('a', 'b', 'c', 'd')
# A fresh private mount namespace per native process. Native tests use
# relative paths only. The harness never mounts on the host's /dev or /sys.
NATIVE = 'pbdcsuramtneivlho'


def native(args, k):
    with tempfile.TemporaryDirectory() as tmp:
        for name in DIRS:
            (Path(tmp) / name).mkdir()
        lib = args.root.resolve() / LIB
        command = ['unshare', '--mount', '--propagation', 'private', '--fork',
                   str(lib / LD), '--inhibit-cache', '--library-path', str(lib),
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
                        {'usr/bin/probe': args.probe.read_bytes()}, directories=DIRS)
    if args.native:
        for k in NATIVE:
            native(args, k)
    for image in args.images:
        print(image, flush=True)
        for k, name in CASES.items():
            with tempfile.TemporaryDirectory() as tmp:
                path = Path(tmp)
                print('running', name, flush=True)
                ram = bundle(image, archive, ['/bin/probe', k], b'')
                result = run(args.runner, path / 'launch.ram', ram, b'', 0x4d350000,
                             (path / 'disk', str(8192)), '--store')
                count, _, posted, completed = result[4:8]
                if count or posted != completed:
                    raise ValueError(f'{name}: unexpected storage traffic {result}')
                print(name, *result, flush=True)


if __name__ == '__main__':
    main()
