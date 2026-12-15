#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Session keys, private payloads and cold copy ownership."""
import argparse
from pathlib import Path
import subprocess
import tempfile

from arm_debian import LD, LIB, bundle, run, userspace

CASES = dict(a='session', b='errors', l='logon', u='user', g='graph', p='permissions',
             v='revoke', n='invalidate', f='fork', e='exec', q='release', m='move', z='large-ring', I='watch-quota', w='save',
             i='cold-input', o='cold-output', d='denied-cold')
WATCH = 'ABCDEFGH'
CASES.update(zip(WATCH, ('watch-abi', 'watch-read', 'watch-ring', 'watch-filter',
                         'watch-loss', 'watch-wake', 'watch-full', 'watch-alias')))
NATIVE = 'ablugpvnfm'


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--native', action='store_true', help='Linux arm64 with private session keys')
    parser.add_argument('--native-watch', action='store_true', help='Linux with CONFIG_KEY_NOTIFICATIONS')
    parser.add_argument('runner', type=Path)
    parser.add_argument('root', type=Path)
    parser.add_argument('probe', type=Path)
    parser.add_argument('images', nargs='*', type=Path)
    args = parser.parse_args()
    if args.native:
        lib = args.root.resolve() / LIB
        for k in NATIVE + (WATCH if args.native_watch else ''):
            with tempfile.TemporaryDirectory(dir='/dev/shm') as tmp:
                command = [lib / LD, '--inhibit-cache', '--library-path', lib, args.probe.resolve(), k]
                p = subprocess.run(command, cwd=tmp, capture_output=True, timeout=8)
                if p.returncode or p.stdout or p.stderr:
                    raise ValueError(f'native {CASES[k]}: {p}')
                print('native', CASES[k], flush=True)
    elif not args.images:
        parser.error('supply images or --native')
    archive = userspace(args.root, (), (LD, 'libc.so.6'), {'usr/bin/probe': args.probe.read_bytes()})
    for image in args.images:
        print(image, flush=True)
        for scenario in (*NATIVE, *WATCH, 'I', 'e', 'q', 'z', 'wiod'):
            with tempfile.TemporaryDirectory() as tmp:
                folder = Path(tmp)
                for k in scenario:
                    print('running', CASES[k], flush=True)
                    ram = bundle(image, archive, ['/bin/probe', k], b'')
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
