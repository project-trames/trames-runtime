#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Check mode, ownership, aliases and descriptor lifetime across Guest boots."""
import argparse
from pathlib import Path
import tempfile

from arm_debian import bundle, check, run, volume


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--native', action='store_true')
    parser.add_argument('runner', type=Path)
    parser.add_argument('root', type=Path)
    parser.add_argument('probe', type=Path)
    parser.add_argument('images', nargs='+', type=Path)
    args = parser.parse_args()
    archive = volume(args.root, args.probe)
    cases = [(key, ['probe', key], b'', b'', 0) for key in ('paths', 'errors', 'devices')]
    if args.native:
        with tempfile.TemporaryDirectory() as directory:
            folder = Path(directory)
            (folder / 'tmp').mkdir()
            check(args, folder, archive, cases)
    for image in args.images:
        print(image, flush=True)
        with tempfile.TemporaryDirectory() as directory:
            folder = Path(directory)
            for name in ('paths', 'errors', 'devices', 'seed', 'user', 'reopen',
                         'threads', 'concurrent'):
                mode = {'threads': '--store-delay', 'concurrent': '--store-early'}.get(name, '--store')
                ram = bundle(image, archive, ['/bin/probe', name], b'')
                result = run(args.runner, folder / 'launch.ram', ram, b'', 0x4d350000,
                             (folder / 'disk', '32768'), mode)
                print(name, *result, flush=True)
                _, _, sent, completed, blocked, progress, idle, stale, early = result[4:]
                if sent != completed:
                    raise ValueError(result)
                if name == 'threads' and not min(blocked, progress, idle, stale):
                    raise ValueError(result)
                if name == 'concurrent' and not early:
                    raise ValueError(result)


if __name__ == '__main__':
    main()
