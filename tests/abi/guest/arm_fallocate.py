#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Compare memory-backed allocation and verify persistent data after a fresh boot."""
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
    names = ('bytes', 'errors', 'growth', 'mappings', 'seals')
    cases = [(name, ['probe', name], b'', b'', 0) for name in names]
    with tempfile.TemporaryDirectory() as directory:
        if args.native:
            check(args, Path(directory), archive, cases)
        for image in args.images:
            print(image, flush=True)
            with tempfile.TemporaryDirectory(dir=directory) as tmp:
                folder = Path(tmp)
                for name in (*names, 'quota', 'volume', 'reopen'):
                    ram = bundle(image, archive, ['/bin/probe', name], b'')
                    result = run(args.runner, folder / 'launch.ram', ram, b'', 0x4d350000,
                                 (folder / 'disk', '8192'))
                    if bool(result[4]) != (name in ("volume", "reopen")):
                        raise ValueError(f'{name} unexpected store traffic')
                    print(name, *result, flush=True)


if __name__ == '__main__':
    main()
