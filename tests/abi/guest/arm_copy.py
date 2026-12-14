#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Exercise regular-file transfers on native Linux, RAM and a cold provider."""
import argparse
from pathlib import Path
import tempfile

from arm_debian import LD, bundle, check, run, userspace

CASES = {
    'o': 'offsets', 'e': 'errors', 'a': 'aliases', 'r': 'readonly', 'm': 'mapped',
    's': 'sendfile', 'i': 'events', 'b': 'fork', 'q': 'quota', 'x': 'cross', 't': 'cat',
    'p': 'seed', 'c': 'cold', 'f': 'io-error', 'h': 'reopen', 'l': 'late-error',
    'u': 'reuse',
}
NATIVE = 'oearmsib'


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--native', action='store_true')
    parser.add_argument('runner', type=Path)
    parser.add_argument('root', type=Path)
    parser.add_argument('probe', type=Path)
    parser.add_argument('images', nargs='+', type=Path)
    args = parser.parse_args()
    archive = userspace(args.root, ('dash', 'cat'), (LD, 'libc.so.6'),
                        {'usr/bin/probe': args.probe.read_bytes()}, directories=('run',))
    if args.native:
        for k in NATIVE:
            with tempfile.TemporaryDirectory() as tmp:
                check(args, Path(tmp), archive, [(CASES[k], ['probe', k], b'', b'', 0)])
    for image in args.images:
        print(image, flush=True)
        for medium in ('ram', 'disk'):
            groups = list(NATIVE + 'qxt')
            if medium == 'disk':
                groups += ['pch', 'pf', 'pl', 'pu']
            for group in groups:
                with tempfile.TemporaryDirectory() as tmp:
                    path = Path(tmp)
                    for k in group:
                        name = medium + '-' + CASES[k]
                        case = ['/bin/probe', k, medium]
                        mode = '--store'
                        if k in 'cu':
                            mode = '--store-delay'
                        if k in 'fl':
                            mode = '--store-fail-read'
                        limit = 32768 if k == 'q' else 4 << 20
                        print('running', name, flush=True)
                        ram = bundle(image, archive, case, b'')
                        result = run(args.runner, path / 'launch.ram', ram, b'', 0x4d350000,
                                     (path / 'disk', str(limit)), mode)
                        count, _, posted, completed = result[4:8]
                        if posted != completed or (medium == 'ram' and count):
                            raise ValueError(f'{name}: unexpected storage traffic {result}')
                        # Two offset blocks and four data blocks. O_DSYNC adds
                        # one flush after the final successful destination write.
                        expected = {'c': 15, 'u': 14, 'f': 4, 'l': 8, 'q': 9, 'h': 6}
                        if medium == 'disk' and k in expected and count != expected[k]:
                            raise ValueError(f'{name}: expected {expected[k]} requests, got {count}')
                        print(name, *result, flush=True)


if __name__ == '__main__':
    main()
