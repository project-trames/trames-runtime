#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Boot tmpfs tests and verify that only explicit system-wide sync visits the provider."""
import argparse
from pathlib import Path
import tempfile

from arm_debian import LD, SAMPLE, bundle, check, run, userspace
from arm_path import NAMES, TREE


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--native', action='store_true')
    parser.add_argument('runner', type=Path)
    parser.add_argument('root', type=Path)
    parser.add_argument('probe', type=Path)
    parser.add_argument('images', nargs='+', type=Path)
    args = parser.parse_args()
    names = ('sparse', 'aliases', 'mapped', 'fork', 'live')
    suites = {'path': 'abcdefghijklmnopABCDEFGHIJKNOPs',
              'metadata': 'pes', 'inotify': 'eldmxvrbapthgi'}
    files = {'usr/bin/probe': args.probe.read_bytes(), 'sample': SAMPLE}
    cases = [(n, ['g', n]) for n in names]
    cases.extend((n, [n]) for n in ('defaults', 'large', 'quota', 'nested', 'policy', 'reservations', 'zero-provider'))
    for suite, keys in suites.items():
        files['usr/bin/' + suite] = args.probe.with_name(suite + '-probe').read_bytes()
        for key in keys:
            label = key
            if suite == 'path':
                label = TREE[ord(key) - ord('A')] if key.isupper() else NAMES[ord(key) - ord('a')]
            cases.append((suite + '-' + label, ['g', '/bin/' + suite, key]))
    cases.append(('exec', ['g', 'exec']))
    cases.append(('shell', ['g', '/bin/dash', '-c',
                            'printf "guest\\n" >/tmp/a && /bin/cat /tmp/a | /bin/cat >/tmp/b && '
                            'read x </tmp/b && test "$x" = guest && /bin/true']))
    archive = userspace(args.root, ('dash', 'cat', 'true'), (LD, 'libc.so.6'), files, directories=('run',))
    if args.native:
        # No native mounts. Each comparative program uses an empty scratch directory.
        for name in names:
            with tempfile.TemporaryDirectory() as d:
                check(args, Path(d), archive, [(name, ['probe', name], b'', b'', 0)])
    for image in args.images:
        print(image, flush=True)
        with tempfile.TemporaryDirectory() as d:
            folder = Path(d)
            for name, argv in cases:
                print('running', name, flush=True)
                ram = bundle(image, archive, ['/bin/probe', *argv], b'')
                result = run(args.runner, folder / 'launch.ram', ram, b'', 0x4d350000,
                             (folder / 'disk', '8192'))
                # The two reboot preparation probes issue sync(2). This must
                # still flush the independent store beneath the tmpfs mount.
                expected = int(name in ('path-prepare', 'path-prepare-tree'))
                if result[4] != expected or result[6:8] != (expected, expected):
                    raise ValueError(f'{name} used external storage: {result}')
                print(name, *result, flush=True)


if __name__ == '__main__':
    main()
