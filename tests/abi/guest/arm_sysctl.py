#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Proc sysctl, live enforcement and cold transfers."""
import argparse
from pathlib import Path
import subprocess
import tempfile

from arm_debian import LD, LIB, bundle, run, userspace

CASES = dict(g='pipe-pressure', h='pipe-policy', u='uts-names', a='metadata', r='readonly', n='numeric', l='rlimit', f='file-count',
             p='permissions', t='birth', k='quota', m='mount', z='archive', q='datagram', b='backlog', c='stream-backlog',
             w='save', i='cold-input', o='cold-output', d='denied-cold')
NATIVE = 'ar'


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--native', action='store_true', help='Linux arm64 read-only comparison')
    parser.add_argument('--pipe-pressure', action='store_true',
                        help='also test native empty pipe growth under the default 4 KiB profile')
    parser.add_argument('runner', type=Path)
    parser.add_argument('root', type=Path)
    parser.add_argument('probe', type=Path)
    parser.add_argument('images', nargs='*', type=Path)
    args = parser.parse_args()
    if args.native:
        lib = args.root.resolve() / LIB
        for k in NATIVE + ('g' if args.pipe_pressure else ''):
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
    shadow = userspace(args.root, (), (LD, 'libc.so.6'),
                       {'usr/bin/probe': args.probe.read_bytes(), 'proc/sys/fs/nr_open': b'987\n'},
                       directories=('a', 'proc', 'proc/sys', 'proc/sys/fs'))
    for image in args.images:
        print(image, flush=True)
        for scenario in (*NATIVE, *'ghunlfptkmqbcz', 'wiod'):
            with tempfile.TemporaryDirectory() as tmp:
                folder = Path(tmp)
                for k in scenario:
                    print('running', CASES[k], flush=True)
                    ram = bundle(image, shadow if k == 'z' else archive, ['/bin/probe', k], b'')
                    reads = [] if k in 'iod' else None
                    result = run(args.runner, folder / 'image', ram, b'', 0x4d350000,
                                 (folder / 'disk', '1048576'), '--store-audit' if reads is not None else '--store',
                                 reads=reads)
                    if k not in 'wiod' and result[4]:
                        raise ValueError(f'nonlocal {result}')
                    expected = [] if k == 'd' else [0, 8192]
                    if reads is not None and sorted(pos for _, pos in reads) != expected:
                        raise ValueError(f'unexpected cold reads {reads}')
                    print(CASES[k], *result, flush=True)


if __name__ == '__main__':
    main()
