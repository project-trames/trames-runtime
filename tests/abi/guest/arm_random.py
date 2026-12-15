#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Seeded devices, random sysctls, fork and storage-backed transfers."""
import argparse
from pathlib import Path
import struct
import subprocess
import tempfile

from arm_debian import LD, LIB, bundle, run, userspace

CASES = dict(r='random', u='urandom', v='vectors', e='poll', a='getrandom', l='identifiers',
             p='parameters', f='fork', n='unprivileged', g='drop', m='mounts', c='admin',
             w='save', b='reboot', i='cold-input', o='cold-output', j='cold-add', d='denied-cold')
NATIVE = 'ruvealpfn'


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--native', action='store_true', help='compare as an unprivileged Linux arm64 user')
    parser.add_argument('runner', type=Path)
    parser.add_argument('root', type=Path)
    parser.add_argument('probe', type=Path)
    parser.add_argument('images', nargs='*', type=Path)
    args = parser.parse_args()
    if args.native:
        lib = args.root.resolve() / LIB
        for k in NATIVE:
            with tempfile.TemporaryDirectory(dir='/dev/shm') as tmp:
                command = [lib / LD, '--inhibit-cache', '--library-path', lib, args.probe.resolve(), k]
                p = subprocess.run(command, cwd=tmp, capture_output=True, timeout=8)
                if p.returncode or p.stdout or p.stderr:
                    raise ValueError(f'native {CASES[k]}: {p}')
                print('native', CASES[k], flush=True)
    elif not args.images:
        parser.error('supply images or --native')
    archive = userspace(args.root, (), (LD, 'libc.so.6'), {'usr/bin/probe': args.probe.read_bytes()},
                        directories=('a',))
    for image in args.images:
        print(image, flush=True)
        with tempfile.TemporaryDirectory() as tmp:
            folder = Path(tmp)
            for target in ('/', '/usr', '/bin', '/usr/bin/probe', '/missing', '/tmp/../tmp', '/tmp/', '/a'):
                ram = bundle(image, archive, ['/bin/probe', 'a'], b'', store_mount=target)
                if target == '/a':
                    struct.pack_into('<Q', ram, 0x11f0d0, 0xf01)
                report = run(args.runner, folder / 'image', ram, b'', 0xe01c, (folder / 'disk', '1048576'))
                if report[0] or report[4]:
                    raise ValueError(f'ran before rejecting {target}')
            ram = bundle(image, archive, ['/bin/probe', 'a'], b'', store_mount='/a')
            if run(args.runner, folder / 'image', ram, b'', 0xe01c)[0]:
                raise ValueError('accepted mount without provider')
            print('rejected invalid targets', 9, flush=True)
        for scenario in (*NATIVE[:-1], *'gmc', 'wbiojd'):
            with tempfile.TemporaryDirectory() as tmp:
                folder = Path(tmp)
                for k in scenario:
                    print('running', CASES[k], flush=True)
                    ram = bundle(image, archive, ['/bin/probe', k], b'')
                    reads = [] if k in 'iojd' else None
                    result = run(args.runner, folder / 'image', ram, b'', 0x4d350000,
                                 (folder / 'disk', '1048576'), '--store-audit' if reads is not None else '--store',
                                 reads=reads)
                    if k not in 'wbiojd' and result[4]:
                        raise ValueError(f'nonlocal {result}')
                    expected = [] if k == 'd' else [0, 8192]
                    if reads is not None and sorted(pos for _, pos in reads) != expected:
                        raise ValueError(f'unexpected cold reads {reads}')
                    print(CASES[k], *result, flush=True)


if __name__ == '__main__':
    main()
