#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Check mount statistics against the private v4 budget across Guest boots."""
import argparse
from pathlib import Path
import tempfile

from arm_debian import SAMPLE, bundle, check, run, volume


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--native', action='store_true')
    parser.add_argument('runner', type=Path)
    parser.add_argument('root', type=Path)
    parser.add_argument('probe', type=Path)
    parser.add_argument('images', nargs='+', type=Path)
    args = parser.parse_args()
    archive = volume(args.root, args.probe)
    cases = [(key, ['probe', key], b'', b'', 0) for key in ('paths', 'devices')]
    if args.native:
        with tempfile.TemporaryDirectory() as directory:
            folder = Path(directory)
            (folder / 'sample').write_bytes(SAMPLE)
            check(args, folder, archive, cases)
    for image in args.images:
        print(image, flush=True)
        with tempfile.TemporaryDirectory() as directory:
            folder = Path(directory)
            for name in ('paths', 'devices', 'archive', 'quota', 'seed', 'mapped',
                         'failure', 'threads', 'concurrent', 'reopen'):
                mode = {'mapped': '--store-audit', 'failure': '--store-fail-read',
                        'threads': '--store-delay', 'concurrent': '--store-early'}.get(name, '--store')
                ram = bundle(image, archive, ['/bin/probe', name], b'')
                reads = [] if name == 'mapped' else None
                result = run(args.runner, folder / 'launch.ram', ram, b'', 0x4d350000,
                             (folder / 'disk', '32768'), mode, reads=reads)
                print(name, *result, reads, flush=True)
                count, _, sent, completed, blocked, progress, idle, stale, early = result[4:]
                if sent != completed or (name in ('paths', 'devices', 'archive') and count):
                    raise ValueError(result)
                if name == 'threads' and not min(blocked, progress, idle, stale):
                    raise ValueError(result)
                if name == 'concurrent' and not early:
                    raise ValueError(result)
                if reads is not None and [pos for _, pos in reads] != [0, 8192]:
                    raise ValueError(reads)


if __name__ == '__main__':
    main()
