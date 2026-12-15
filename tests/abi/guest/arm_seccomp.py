#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Compare syscall filtering and address-space protections in independent processes."""
import argparse
from pathlib import Path
import tempfile

from arm_debian import check, volume

COMMON = ('arguments', 'blocked', 'controls', 'deny-write-exec', 'fatal', 'group-kill',
          'kill-thread', 'limit', 'no-inherit', 'sync', 'trap', 'unsynced')
GUEST = ('exec', 'image', 'privilege', 'restricted')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--native', action='store_true')
    parser.add_argument('runner', type=Path)
    parser.add_argument('root', type=Path)
    parser.add_argument('probe', type=Path)
    parser.add_argument('images', nargs='+', type=Path)
    args = parser.parse_args()
    archive = volume(args.root, args.probe)
    cases = [(name, ['probe', name], b'', b'', 0) for name in COMMON + GUEST]
    with tempfile.TemporaryDirectory() as directory:
        folder = Path(directory)
        if args.native:
            check(args, folder, archive, cases[:len(COMMON)])
        for image in args.images:
            print(image, flush=True)
            check(args, folder, archive, cases, image)


if __name__ == '__main__':
    main()
