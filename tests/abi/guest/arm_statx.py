#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Compare statx metadata and task-name lifecycle with native Linux arm64."""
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
    names = ('files', 'errors', 'mounts', 'links', 'bounds', 'inherit', 'handoff')
    cases = [(name, ['probe', name], b'', b'', 0) for name in names]
    with tempfile.TemporaryDirectory() as directory:
        folder = Path(directory)
        if args.native:
            (folder / 'sample').write_bytes(SAMPLE)
            (folder / 'tmp').mkdir()
            check(args, folder, archive, cases[:-1])
        for image in args.images:
            print(image, flush=True)
            check(args, folder, archive, [case for case in cases if case[0] != 'links'], image)
            for name in ('links', 'x-page'):
                with tempfile.TemporaryDirectory() as disk:
                    ram = bundle(image, archive, ['/bin/probe', name], b'')
                    result = run(args.runner, folder / 'launch.ram', ram, b'', 0x4d350000,
                                 (Path(disk) / 'disk', '32768'))
                    print(name, *result, flush=True)


if __name__ == '__main__':
    main()
