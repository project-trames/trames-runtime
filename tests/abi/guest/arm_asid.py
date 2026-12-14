#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""AArch64 address-space handoff, reuse and revocation across inactive banks."""
import argparse
from pathlib import Path
import tempfile

from arm_debian import LD, bundle, check, run, userspace


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--native', action='store_true')
    parser.add_argument('--repeat', type=int, default=1)
    parser.add_argument('runner', type=Path)
    parser.add_argument('root', type=Path)
    parser.add_argument('probe', type=Path)
    parser.add_argument('images', type=Path, nargs='+')
    args = parser.parse_args()
    if args.repeat < 1:
        parser.error('--repeat must be positive')
    archive = userspace(args.root, (), (LD, 'libc.so.6'), {'usr/bin/probe': args.probe.read_bytes()})
    cases = ('control', 'switch', 'recycle', 'truncate', 'private')
    if args.native:
        with tempfile.TemporaryDirectory() as directory:
            folder = Path(directory)
            (folder / 'tmp').mkdir()
            check(args, folder, archive, [(n, ['probe', n], b'', b'', 0) for n in cases])
    for image in args.images:
        print(image, flush=True)
        with tempfile.TemporaryDirectory() as directory:
            folder = Path(directory)
            for i in range(args.repeat):
                for name in cases if not i else cases[:2]:
                    ram = bundle(image, archive, ['/usr/bin/probe', name], b'')
                    disk = (folder / 'disk', '65536') if name in ('truncate', 'private') else None
                    result = run(args.runner, folder / 'launch.ram', ram, b'', 0x4d350000, disk)
                    print(name, *result, flush=True)


if __name__ == '__main__':
    main()
