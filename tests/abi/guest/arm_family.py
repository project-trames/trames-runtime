#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Thread groups, child ownership and exit, with Linux references."""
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
    parser.add_argument('images', type=Path, nargs='+')
    args = parser.parse_args()
    volume = userspace(args.root, (), (LD, 'libc.so.6'), {'usr/bin/probe': args.probe.read_bytes()})

    cases = [(name, ['probe', name], b'', b'', 0) for name in
             ('capacity', 'leader', 'ownership', 'waiters', 'stop', 'vfork', 'recipient', 'zombies', 'group-exit')]

    with tempfile.TemporaryDirectory() as tmp:
        folder = Path(tmp)
        if args.native:
            check(args, folder, volume, cases + [('many', ['probe', 'many'], b'', b'', 0),
                                                ('asid', ['probe', 'asid'], b'', b'', 0)])
        for image in args.images:
            print(image, flush=True)
            check(args, folder, volume, cases + [('many', ['probe', 'many-limit'], b'', b'', 0),
                                                   ('asid', ['probe', 'asid-limit'], b'', b'', 0),
                                                   ('nproc', ['probe', 'nproc'], b'', b'', 0)], image)


if __name__ == '__main__':
    main()
