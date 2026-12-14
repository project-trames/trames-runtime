#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Local IP stream lifecycle on ARM64 Linux and single-vCPU Guest."""
import argparse
from pathlib import Path
import tempfile

from arm_debian import LD, check, userspace


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--native', action='store_true')
    parser.add_argument('runner', type=Path)
    parser.add_argument('root', type=Path)
    parser.add_argument('probe', type=Path)
    parser.add_argument('images', nargs='+', type=Path)
    args = parser.parse_args()
    archive = userspace(args.root, (), (LD, 'libc.so.6'), {'usr/bin/probe': args.probe.read_bytes()})
    cases = [(name, ['probe', name], b'', b'', 0) for name in
             ('4', '6', 'dual', 'only', 'mapped', 'refused', 'keepalive', 'bind',
              'pending', 'stress', 'tuple', 'half', 'zero-linger')]
    with tempfile.TemporaryDirectory() as tmp:
        folder = Path(tmp)
        if args.native:
            check(args, folder, archive, cases)
        cases.append(('isolated', ['probe', 'isolated'], b'', b'', 0))
        for image in args.images:
            print(image, flush=True)
            check(args, folder, archive, cases, image)


if __name__ == '__main__':
    main()
