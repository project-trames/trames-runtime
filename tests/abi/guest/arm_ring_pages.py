#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Exercise inherited io_uring files, EL1 frame audit and dynamic EL0 aliases."""
import argparse
from pathlib import Path
import tempfile

from arm_debian import LD, bundle, run, userspace


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('runner', type=Path)
    parser.add_argument('root', type=Path)
    parser.add_argument('probe', type=Path)
    parser.add_argument('images', nargs='+', type=Path)
    args = parser.parse_args()
    archive = userspace(args.root, (), (LD, 'libc.so.6'), {'usr/bin/probe': args.probe.read_bytes()})
    for image in args.images:
        with tempfile.TemporaryDirectory() as tmp:
            folder = Path(tmp)
            ram = bundle(image, archive, ['/bin/probe'], b'')
            result = run(args.runner, folder / 'image', ram, b'', 0x4d350000,
                         (folder / 'disk', '1048576'), '--store')
            if result[4]:
                raise ValueError(f'nonlocal {result}')
            print(image, *result, flush=True)
            for extra in (['write'], ['pairs', 'cold', 'copy'], ['read', 'cold']):
                ram = bundle(image, archive, ['/bin/probe', *extra], b'')
                result = run(args.runner, folder / 'image', ram, b'', 0x4d350000,
                             (folder / 'disk', '1048576'), '--store')
                # Two blocks plus creation/lookup. The write boot also has
                # O_DSYNC, three allocations (one failed), truncate and datasync.
                expected = 9 if extra[0] == 'write' else 3
                if result[4] != expected or result[6:8] != (expected, expected):
                    raise ValueError(f'missing storage handoff {result}')
                print(image, extra[0], *result, flush=True)


if __name__ == '__main__':
    main()
