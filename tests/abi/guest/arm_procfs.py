#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Check process identity through live procfs entries, zombie and detached mount lifetimes."""
import argparse
from pathlib import Path
import tempfile

from arm_debian import check, volume


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--native', action='store_true')
    parser.add_argument('runner', type=Path)
    parser.add_argument('root', type=Path)
    parser.add_argument('probe', type=Path)
    parser.add_argument('images', nargs='+', type=Path)
    args = parser.parse_args()
    archive = volume(args.root, args.probe)
    names = ('identity', 'lifetime', 'common-score', 'executable', 'pinned', 'replace', 'mounted', 'footprint',
             'adjustment', 'privilege', 'oom-mount', 'zombie-score')
    cases = [(name, ['probe', name], b'', b'', 0) for name in names]
    with tempfile.TemporaryDirectory() as directory:
        folder = Path(directory)
        if args.native:
            # Never mount a filesystem in the host namespace.
            check(args, folder, archive, cases[:5])
        for image in args.images:
            print(image, flush=True)
            check(args, folder, archive, cases, image)


if __name__ == '__main__':
    main()
