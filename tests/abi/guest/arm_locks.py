#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""POSIX, OFD and flock control, waiting and lifetime on arm64."""
import argparse
from pathlib import Path
import tempfile

from arm_debian import bundle, check, run, volume


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--native', action='store_true')
    parser.add_argument('runner', type=Path)
    parser.add_argument('root', type=Path)
    parser.add_argument('probe', type=Path)
    parser.add_argument('images', nargs='+', type=Path)
    args = parser.parse_args()
    archive = volume(args.root, args.probe)
    cases = ('errors', 'ranges', 'growth', 'u-posix-reuse', 'v-ofd-reuse', 'aliases', 'descriptions', 'inherit', '0-posix',
             '1-ofd', '2-flock', '3-interrupt', '4-restart', 'cycle', 'sqlite',
             'mapped', 'threads', 'final-exit')
    if args.native:
        for name in cases:
            with tempfile.TemporaryDirectory() as directory:
                folder = Path(directory)
                (folder / 'tmp').mkdir()
                check(args, folder, archive, [(name, ['probe', name], b'', b'', 0)])
    for image in args.images:
        print(image, flush=True)
        with tempfile.TemporaryDirectory() as directory:
            folder = Path(directory)
            for name in (*cases, 'x-exec'):
                ram = bundle(image, archive, ['/bin/probe', name], b'')
                print('running', name, flush=True)
                result = run(args.runner, folder / 'launch.ram', ram, b'', 0x4d350000,
                             (folder / name, '32768'))
                print(name, *result, flush=True)


if __name__ == '__main__':
    main()
