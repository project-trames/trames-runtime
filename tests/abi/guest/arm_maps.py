#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Check proc maps against ELF, faults, live descriptors and process lifetimes."""
import argparse
from pathlib import Path
import tempfile

from arm_debian import LD, bundle, run, userspace
from arm_memfd import native

CASES = {'A': 'shared-dense', 'B': 'shared-sparse', 'C': 'shared-terabytes',
         'D': 'futex-dense', 'E': 'futex-sparse', 'F': 'futex-alias', 'G': 'shared-charge',
         'a': 'attributes', 'd': 'dense', 's': 'sparse', 'f': 'memfd', 'w': 'disk',
         'l': 'lifetime', 't': 'tmpfs', 'm': 'mount', 'e': 'exec', 'p': 'credentials', 'h': 'heap',
         'b': 'wide', 'c': 'mixed', 'u': 'reclaim', 'g': 'growth',
         'z': 'terabytes', 'j': 'accounting', 'v': 'windows', 'k': 'pooled'}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--native', action='store_true')
    parser.add_argument('runner', type=Path)
    parser.add_argument('root', type=Path)
    parser.add_argument('probe', type=Path)
    parser.add_argument('images', nargs='+', type=Path)
    args = parser.parse_args()
    archive = userspace(args.root, (), (LD, 'libc.so.6'), {'usr/bin/probe': args.probe.read_bytes()})
    if args.native:
        for k in 'ABCDEFadsfwlbcugzk':
            native(args, k, CASES)
    for image in args.images:
        print(image, flush=True)
        for k, case in CASES.items():
            print('running', case, flush=True)
            with tempfile.TemporaryDirectory() as tmp:
                folder = Path(tmp)
                ram = bundle(image, archive, ['/bin/probe', k], b'')
                store = (folder / 'disk', '1048576') if k in 'Fwftc' else None
                print(case, *run(args.runner, folder / 'boot.ram', ram, b'', 0x4d350000, store),
                      flush=True)


if __name__ == '__main__':
    main()
