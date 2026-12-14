#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Check inotify event order, descriptor lifetime and wakeups across Guest boots."""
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
    shared = ('errors', 'lifetime', 'directories', 'masks', 'xunlink', 'vector',
              'replace', 'blocking', 'async', 'poll', 'overflow',
              'two-pages', 'held-cwd', 'group-exchange', 'instance', 'job')
    cases = [(key, ['probe', key], b'', b'', 0) for key in shared]
    if args.native:
        with tempfile.TemporaryDirectory() as directory:
            folder = Path(directory)
            (folder / 'tmp').mkdir()
            (folder / 'sample').write_bytes(SAMPLE)
            check(args, folder, archive, cases)
    for image in args.images:
        print(image, flush=True)
        with tempfile.TemporaryDirectory() as directory:
            folder = Path(directory)
            for name in (*shared, 'seed', 'cold', 'quota', 'user-buffer', 'failure'):
                mode = {'blocking': '--store-delay', 'async': '--store-early',
                        'user-buffer': '--store-audit', 'failure': '--store-fail-read'}.get(name, '--store')
                reads = [] if name == 'user-buffer' else None
                print('running', name, flush=True)
                ram = bundle(image, archive, ['/bin/probe', name], b'')
                result = run(args.runner, folder / 'launch.ram', ram, b'', 0x4d350000,
                             (folder / 'disk', '32768'), mode, reads=reads)
                print(name, *result, reads, flush=True)
                count, _, sent, completed, _, _, idle, stale, early = result[4:]
                if sent != completed:
                    raise ValueError(result)
                if name in ('masks', 'overflow') and count:
                    raise ValueError(result)
                if reads is not None and [pos for _, pos in reads] != [0, 8192]:
                    raise ValueError(reads)
                if name == 'blocking' and not min(idle, stale):
                    raise ValueError(result)
                if name == 'async' and not early:
                    raise ValueError(result)


if __name__ == '__main__':
    main()
