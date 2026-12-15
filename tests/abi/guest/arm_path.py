#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Run one PIE against native temporary directories and private v4 volumes."""
import argparse
from pathlib import Path
import subprocess
import tempfile

from arm_debian import ENV, LIB, LD, bundle, volume, run

NAMES = (
    'stream', 'seqpacket', 'datagram', 'metadata', 'rebind', 'stale',
    'rename', 'exchange', 'orphan', 'replace', 'mknod', 'directory',
    'reuse', 'fork', 'rights', 'prepare', 'recover', 'absent', 'capacity', 'quota',
    'delayed-bind', 'early-bind',
)


TREE = (
    'parent-move', 'detached', 'scoped', 'cycle', 'aliases', 'link-flags',
    'directory-errors', 'exchange-tree', 'enumerated', 'socket-alias',
    'prepare-tree', 'recover-tree', 'check-tree', 'cwd-fork', 'deep', 'empty-path',
    'targeted', 'paged', 'hidden-alias', 'cold-symlink', 'cold-sendmmsg', 'cold-inode', 'openat2',
)


def check(args, archive, image=None):
    root, probe = args.root.resolve(), args.probe.resolve()
    lib = root / LIB
    paths = ['pqr' if k == 'p' else k for k in 'abcdefghijklmnop']
    paths += list('ABCDEFGHIJ') + ['KLM', 'N', 'O', 'P']
    paths += ['sQRSV', 'TU', 'W']
    if image:
        paths += ['t', 'u', 'v']
    for group in paths:
        with tempfile.TemporaryDirectory() as d:
            folder = Path(d)
            (folder / 'tmp').mkdir()
            for k in group:
                name = TREE[ord(k) - ord('A')] if k.isupper() else NAMES[ord(k) - ord('a')]
                if image is None:
                    command = [lib / LD, '--inhibit-cache', '--library-path', lib, probe, k]
                    result = subprocess.run(command, cwd=folder, env=ENV, capture_output=True, timeout=8)
                    if result.returncode or result.stdout or result.stderr:
                        raise ValueError(f'native {name}: {result}')
                    print('native', name, flush=True)
                    continue
                ram = bundle(image, archive, ['/bin/probe', k], b'')
                store = (folder / 'disk', '8' if k == 't' else '8192')
                print('running', name, flush=True)
                mode = {'u': '--store-delay', 'v': '--store-early'}.get(k, '--store')
                directory = []
                report = run(args.runner, folder / 'path.ram', ram, b'', 0x4d350000, store, mode,
                             directory=directory)
                requests, _, parked, completed, blocked, progress, idle, stale, early = report[4:]
                if k in 'uv' and (requests, parked, completed) != (2, 2, 2):
                    raise ValueError(f'unbalanced bind: {report}')
                if k == 'u' and (blocked != 1 or not min(progress, idle, stale)):
                    raise ValueError(f'no concurrent bind: {report}')
                if k == 'v' and not early:
                    raise ValueError(f'no early completion: {report}')
                if k == 'r' and report[4]:
                    raise ValueError('removed nodes returned after reboot')
                queries = {'s': [0, 0, 0], 'Q': [3, 0, 0], 'R': [2, 5, 0], 'S': [4, 0, 0],
                           'T': [0, 0, 0], 'U': [3, 0, 0], 'V': [4, 0, 0]}
                if k in queries and directory != queries[k]:
                    raise ValueError(f'{name} unexpected directory requests {directory}')
                print(name, *report, *directory, flush=True)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--native', action='store_true')
    parser.add_argument('runner', type=Path)
    parser.add_argument('root', type=Path)
    parser.add_argument('probe', type=Path)
    parser.add_argument('images', nargs='+', type=Path)
    options = parser.parse_args()
    archive = volume(options.root, options.probe)
    if options.native:
        check(options, archive)
    for template in options.images:
        print(template, flush=True)
        check(options, archive, template)
