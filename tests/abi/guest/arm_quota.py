#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Check quota admission, including legitimate ENOSYS on non-quota mounts."""
import argparse
from pathlib import Path
import tempfile

from arm_debian import SAMPLE, bundle, check, run, volume


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--native', action='store_true')
    parser.add_argument('runner', type=Path)
    parser.add_argument('root', type=Path)
    parser.add_argument('probe', type=Path)
    parser.add_argument('images', nargs='+', type=Path)
    args = parser.parse_args()
    archive = volume(args.root, args.probe)
    common = ('paths', 'files', 'all', 'fds')
    if args.native:
        with tempfile.TemporaryDirectory() as directory:
            folder = Path(directory)
            (folder / 'sample').write_bytes(SAMPLE)
            check(args, folder, archive, [(n, ['probe', n], b'', b'', 0) for n in common])
    for image in args.images:
        print(image, flush=True)
        with tempfile.TemporaryDirectory() as directory:
            folder = Path(directory)
            for name in (*common, 'mounts', 'seed', 'mapped'):
                ram = bundle(image, archive, ['/bin/probe', name], b'')
                reads = [] if name == 'mapped' else None
                store = (folder / 'disk', '32768') if name in ('seed', 'mapped') else None
                mode = '--store-audit' if reads is not None else '--store'
                expected = (443,) if name in ('fds', 'mounts', 'mapped') else ()
                result = run(args.runner, folder / 'launch.ram', ram, b'', 0x4d350000,
                             store, mode, reads=reads, expected_missing=expected)
                print(name, *result, reads, flush=True)
                if reads is not None and [pos for _, pos in reads] != [8192, 0]:
                    raise ValueError(reads)


if __name__ == '__main__':
    main()
