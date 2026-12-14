#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""File handles on Guest mounts and a local Linux tmpfs reference."""
import argparse
from pathlib import Path
import subprocess
import tempfile

from arm_debian import LD, LIB, bundle, run, userspace

CASES = dict(a='abi', e='errors', o='reopen', p='privilege', l='bounds', g='kernfs',
             c='cgroup', t='controller', n='inotify', i='identity', v='views', w='save', s='cold-input', r='cold-output',
             d='denied-cold', f='volume-fid', b='short-buffer', k='kernfs-fit', z='absent')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--native', action='store_true', help='Linux arm64 with CAP_DAC_READ_SEARCH')
    parser.add_argument('runner', type=Path)
    parser.add_argument('root', type=Path)
    parser.add_argument('probe', type=Path)
    parser.add_argument('images', nargs='*', type=Path)
    args = parser.parse_args()
    if args.native:
        lib = args.root.resolve() / LIB
        for k in 'aeoplgn':
            with tempfile.TemporaryDirectory(dir='/dev/shm') as tmp:
                command = [lib / LD, '--inhibit-cache', '--library-path', lib, args.probe.resolve(), k+'n']
                p = subprocess.run(command, cwd=tmp, capture_output=True, timeout=8)
                if p.returncode or p.stdout or p.stderr:
                    raise ValueError(f'native {CASES[k]}: {p}')
                print('native', CASES[k], flush=True)
    elif not args.images:
        parser.error('supply images or --native')
    archive = userspace(args.root, (), (LD, 'libc.so.6'), {'usr/bin/probe': args.probe.read_bytes()},
                        directories=('a', 'b', 'c'))
    for image in args.images:
        print(image, flush=True)
        for scenario in (*'aeoplcivtn', 'wfsrdbkz'):
            with tempfile.TemporaryDirectory() as tmp:
                folder = Path(tmp)
                for k in scenario:
                    print('running', CASES[k], flush=True)
                    ram = bundle(image, archive, ['/bin/probe', k], b'')
                    reads = [] if k in 'srdfbkz' else None
                    result = run(args.runner, folder / 'image', ram, b'', 0x4d350000,
                                 (folder / 'disk', '1048576'), '--store-audit' if reads is not None else '--store',
                                 reads=reads)
                    if k not in 'wfsrdbkz' and result[4]:
                        raise ValueError(f'nonlocal {result}')
                    expected = {'d': [8192], 'f': [], 'b': [16384], 'k': [24576], 'z': []}.get(k, [0, 8192])
                    if reads is not None and sorted(pos for _, pos in reads) != expected:
                        raise ValueError(f'unexpected cold reads {reads}')
                    print(CASES[k], *result, flush=True)


if __name__ == '__main__':
    main()
