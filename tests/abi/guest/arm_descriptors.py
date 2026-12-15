#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Close and detach descriptor ranges under the Debian loader."""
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
    cases = [(key, ['probe', key], b'', b'', 0) for key in ('bounds', 'query', 'fork', 'shared', 'reuse', 'last-writer')]
    with tempfile.TemporaryDirectory() as directory:
        folder = Path(directory)
        (folder / 'sample').write_bytes(SAMPLE)
        if args.native:
            check(args, folder, archive, cases)
        for i, image in enumerate(args.images):
            print(image, flush=True)
            check(args, folder, archive, cases + [('exec', ['probe', 'exec'], b'', b'', 0)], image)
            ram = bundle(image, archive, ['/bin/probe', 'pending'], b'')
            result = run(args.runner, folder / 'launch.ram', ram, b'', 0x4d350000,
                         (folder / f'disk-{i}', '8388608'), '--store-delay')
            sent, completed, _, progress, idle, stale = result[6:12]
            if sent != completed or sent < 2 or not min(progress, idle, stale):
                raise ValueError(result)
            print('pending', *result, flush=True)


if __name__ == '__main__':
    main()
