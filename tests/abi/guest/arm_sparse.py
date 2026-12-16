#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Large anonymous reservations and task scheduling, with Linux references."""
import argparse
from pathlib import Path
import tempfile

from arm_debian import LD, check, userspace


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--native', action='store_true')
    parser.add_argument('--scheduling', action='store_true')
    parser.add_argument('runner', type=Path)
    parser.add_argument('root', type=Path)
    parser.add_argument('probe', type=Path)
    parser.add_argument('images', type=Path, nargs='+')
    args = parser.parse_args()
    common, extra = (('affinity parameters sched-attr nice', 'group') if args.scheduling else
                     ('range inherit cycle split address limit-exec', 'usage exec budget fragments'))
    volume = userspace(args.root, (), (LD, 'libc.so.6'), {'usr/bin/probe': args.probe.read_bytes()})

    def cases(names):
        return [(name, ['probe', name], b'', b'', 0) for name in names.split()]

    with tempfile.TemporaryDirectory() as tmp:
        folder = Path(tmp)
        if args.native:
            check(args, folder, volume, cases(common))
        for image in args.images:
            print(image, flush=True)
            check(args, folder, volume, cases(common) + cases(extra), image)


if __name__ == '__main__':
    main()
