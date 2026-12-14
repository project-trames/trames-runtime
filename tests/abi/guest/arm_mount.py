#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Exercise mount and umount2 inside the private AArch64 Guest only."""
import argparse
from pathlib import Path
import tempfile

from arm_debian import LD, bundle, check, run, userspace


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('runner', type=Path)
    parser.add_argument('root', type=Path)
    parser.add_argument('probe', type=Path)
    parser.add_argument('images', nargs='+', type=Path)
    args = parser.parse_args()
    archive = userspace(args.root, (), (LD, 'libc.so.6'),
                        {'usr/bin/probe': args.probe.read_bytes(), 'sys/old': b'old'},
                        directories=('sys', 'mnt'))
    names = ('views', 'device', 'bind', 'nested', 'stack', 'proc', 'errors', 'limits', 'fork', 'uts')
    cases = [(name, ['probe', name], b'', b'', 0) for name in names]
    cases.append(('console', ['probe', 'console'], b'', b'boot', 0))
    with tempfile.TemporaryDirectory() as directory:
        folder = Path(directory)
        for image in args.images:
            print(image, flush=True)
            check(args, folder, archive, cases, image)
            with tempfile.TemporaryDirectory() as disk:
                ram = bundle(image, archive, ['/bin/probe', 'writable'], b'')
                report = run(args.runner, folder / 'launch.ram', ram, b'', 0x4d350000,
                             (Path(disk) / 'disk', '32768'))
                print('writable', *report, flush=True)


if __name__ == '__main__':
    main()
