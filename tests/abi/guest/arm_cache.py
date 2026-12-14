#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Count block requests across fresh address spaces and real v4 reopen."""
import argparse
from pathlib import Path
import subprocess
import tempfile

from arm_debian import ENV, LIB, LD, bundle, volume, run


def check(args, archive, image=None):
    root, probe = args.root.resolve(), args.probe.resolve()
    blocks = ((root / 'usr/bin/true').stat().st_size + 8191) // 8192
    cases = {
        'a': ('populate', 23), 'b': ('metadata', 0), 'c': ('readv-evict', 22),
        'd': ('alias-hits', 3), 'e': ('sendfile', 2), 'f': ('fork', 2),
        'g': ('patch', 7), 'h': ('durable', 21), 'i': ('quota', 5),
        'j': ('sparse', 6), 'k': ('install', blocks + 1), 'l': ('exec', blocks),
        'm': ('invalid', 2), 'n': ('exec-error', 1),
    }
    groups = ['abcdeffgh' if image else 'abcdefgh', 'j']
    if image:
        groups += ['i', 'kl', 'mn']
    for group in groups:
        with tempfile.TemporaryDirectory() as d:
            folder = Path(d)
            (folder / 'tmp').mkdir()
            for i, k in enumerate(group):
                label, expected = cases[k]
                if image is None:
                    lib = root / LIB
                    result = subprocess.run([lib / LD, '--inhibit-cache', '--library-path', lib, probe, k],
                                            cwd=folder, env=ENV, capture_output=True, timeout=8)
                    if result.returncode or result.stdout or result.stderr:
                        raise ValueError(f'native {label}: {result}')
                    print('native', label, flush=True)
                    continue
                mode = '--store'
                if k == 'f':
                    mode = '--store-early' if group[i-1] == k else '--store-delay'
                    label += mode
                print('running', label, flush=True)
                ram = bundle(image, archive, ['/bin/probe', k], b'')
                store = (folder / 'disk', '8192' if k == 'i' else '1048576')
                result = run(args.runner, folder / 'image.ram', ram, b'', 0x4d350000, store, mode)
                count, _, parked, completed, blocked, progress, idle, stale, early = result[4:]
                print(label, *result, flush=True)
                # The O_DSYNC quota case flushes its committed prefix while
                # the writer remains parked for the failed second block.
                waits = expected - int(k == 'i')
                if (count, parked, completed) != (expected, waits, waits):
                    raise ValueError(f'{label} expected {expected} transfers: {result}')
                if mode == '--store-delay' and (blocked != 1 or not min(progress, idle, stale)):
                    raise ValueError(f'no concurrent progress: {result}')
                if mode == '--store-early' and not early:
                    raise ValueError(f'no early completion: {result}')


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
