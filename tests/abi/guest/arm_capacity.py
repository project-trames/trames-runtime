#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Compare high descriptors, multiword waits and exhaustion with Linux."""
import argparse
from pathlib import Path
import tempfile

from arm_debian import SAMPLE, bundle, check, run, volume


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--native', action='store_true')
    parser.add_argument('--legacy', action='store_true', help='provider without extended heap')
    parser.add_argument('runner', type=Path)
    parser.add_argument('root', type=Path)
    parser.add_argument('probe', type=Path)
    parser.add_argument('images', nargs='+', type=Path)
    args = parser.parse_args()
    archive = volume(args.root, args.probe)
    names = ('bounds', 'sets', 'array', 'wake', 'epoll', 'dense', 'full', 'grant', 'handoff', 'pressure')
    cases = [(name, ['probe', name], b'', b'', 0) for name in names]
    with tempfile.TemporaryDirectory() as directory:
        folder = Path(directory)
        if args.native:
            (folder / 'sample').write_bytes(SAMPLE)
            check(args, folder, archive, cases[:-3])
        for image in args.images:
            print(image, flush=True)
            if args.legacy:
                check(args, folder, archive, [('legacy', ['probe', 'legacy'], b'', b'', 0)], image)
                continue
            check(args, folder, archive, cases, image)
            with tempfile.TemporaryDirectory() as disk:
                ram = bundle(image, archive, ['/bin/probe', 'x-page'], b'')
                result = run(args.runner, folder / 'launch.ram', ram, b'', 0x4d350000,
                             (Path(disk) / 'disk', '32768'))
                print('x-page', *result, flush=True)


if __name__ == '__main__':
    main()
