#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Private Linux comparison and Guest launch-filesystem bind, pivot and chroot."""
import argparse
from pathlib import Path
import tempfile

from arm_debian import LD, bundle, run, userspace
from arm_mount_cases import native

CASES = dict(f='file', p='pivot', s='stack', e='errors', j='chroot',
             a='archive', w='volume', r='cold', v='recursive', g='peers', i='implicit', k='copied-cwd')
DIRS = ('a', 'b', 'c', 'd')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--native', action='store_true')
    parser.add_argument('runner', type=Path)
    parser.add_argument('root', type=Path)
    parser.add_argument('probe', type=Path)
    parser.add_argument('images', nargs='*', type=Path)
    args = parser.parse_args()
    if args.native:
        for key in 'fpsej':
            native(args, key, CASES, DIRS)
    if not args.images and not args.native:
        parser.error('provide an image or --native')
    archive = userspace(args.root, (), (LD, 'libc.so.6'),
                        {'usr/bin/probe': args.probe.read_bytes()}, directories=DIRS)
    for image in args.images:
        print(image, flush=True)
        with tempfile.TemporaryDirectory() as tmp:
            folder = Path(tmp)
            for key, name in CASES.items():
                print('running', name, flush=True)
                disk = folder / ('volume' if key == 'r' else name)
                ram = bundle(image, archive, ['/bin/probe', key], b'')
                result = run(args.runner, folder / 'launch.ram', ram, b'', 0x4d350000,
                             (disk, '1048576'), '--store')
                if result[6] != result[7] or (key in 'wrv' and not result[4]):
                    raise ValueError(f'{name} provider accounting {result}')
                print(name, *result, flush=True)


if __name__ == '__main__':
    main()
