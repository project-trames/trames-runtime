#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Count block requests across fresh address spaces and real v4 reopen."""
import argparse
from pathlib import Path
import struct
import subprocess
import tempfile

from arm_debian import ENV, LIB, LD, bundle, volume, run


def elf_blocks(path):
    """Independent count of 8 KiB blocks covering ELF metadata and load pages."""
    data = path.read_bytes()
    off = struct.unpack_from('<Q', data, 32)[0]
    num = struct.unpack_from('<H', data, 56)[0]
    touched = {0}
    touched.update(range(off // 8192, (off + num * 56 + 8191) // 8192))
    for pos in range(off, off + num * 56, 56):
        kind, _, start, _, _, size = struct.unpack_from('<IIQQQQ', data, pos)
        if kind in (1, 3) and size:
            touched.update(range(start // 8192, (start + size + 8191) // 8192))
    return len(touched)


def check(args, archive, image=None):
    root, probe = args.root.resolve(), args.probe.resolve()
    blocks = ((root / 'usr/bin/true').stat().st_size + 8191) // 8192
    bash, ld = root / 'usr/bin/bash', root / LIB / LD
    installed = sum((path.stat().st_size + 8191) // 8192 for path in (bash, ld))
    small = elf_blocks(root / 'usr/bin/true')
    loaded = elf_blocks(bash) + elf_blocks(ld)
    libraries = [root / LIB / name for name in ('libc.so.6', 'libtinfo.so.6')]
    lib_blocks = sum((path.stat().st_size + 8191) // 8192 for path in libraries)
    cases = {
        'a': ('populate', 23), 'b': ('metadata', 0), 'c': ('readv-evict', 22),
        'd': ('alias-hits', 3), 'e': ('sendfile', 2), 'f': ('fork', 2),
        'g': ('patch', 7), 'h': ('durable', 21), 'i': ('quota', 5),
        'j': ('sparse', 6), 'k': ('install', blocks + 1), 'l': ('exec', small),
        'm': ('invalid', 2), 'n': ('exec-error', 0),
        'o': ('install-bash', installed + 4), 'p': ('cold-bash', loaded),
        'q': ('vfork-bash', loaded), 'r': ('damage-loader', 1),
        's': ('exec-rollback', elf_blocks(bash) + 3),
        't': ('relocate-interp', 3), 'u': ('split-interp', loaded + 2),
        'w': ('modified-exec', 2),
        'v': ('fork-execs', loaded + small),
        'x': ('install-libraries', lib_blocks + 2),
        'y': ('mapped-libraries', loaded + lib_blocks),
        'z': ('vfork-libraries', loaded + lib_blocks),
        # 21 cold blocks, three writes, three resizes, two unlinks
        # and one create/write pair after the descriptors are closed.
        'A': ('file-mapping', 21 + 3 + 3 + 2 + 2),
        'B': ('mapping-rollback', 4),
        'C': ('mapping-write-race', 4),
    }
    groups = ['abcdeffgh' if image else 'abcdefgh', 'j', 'aA']
    if image:
        groups += ['i', 'B', 'aC', 'kl', 'mn', 'okwpqvturs', 'oxyz']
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
                if k in 'wC':
                    mode = '--store-delay'
                if k == 'f':
                    mode = '--store-early' if group[i-1] == k else '--store-delay'
                    label += mode
                print('running', label, flush=True)
                ram = bundle(image, archive, ['/bin/probe', k], b'')
                limit = 8192 if k == 'i' else (12 if 'x' in group else 8) << 20
                store = (folder / 'disk', str(limit))
                directory = []
                result = run(args.runner, folder / 'image.ram', ram, b'', 0x4d350000, store, mode,
                             directory=directory)
                lookups = 0 if k in 'aijmoB' or k == 'k' and i == 0 else (
                    4 if k in 'yz' else 3 if k in 'vA' else 2 if k in 'dfgpqsuwxC' else 1)
                # Bash checks the link count of its working directory.
                if directory != [lookups, 0, int(k in 'pquvyz')]:
                    raise ValueError(f'{label} unexpected namespace requests {directory}')
                expected += sum(directory)
                count, _, parked, completed, blocked, progress, idle, stale, early = result[4:]
                print(label, *result, *directory, flush=True)
                # The O_DSYNC quota case flushes its committed prefix while
                # the writer remains parked for the failed second block.
                waits = expected - int(k == 'i')
                if (count, parked, completed) != (expected, waits, waits):
                    raise ValueError(f'{label} expected {expected} transfers: {result}')
                # While both execs need the grant they take turns. Either
                # image can begin first, or finish before the other starts.
                if k == 'v' and blocked > 2 * (small + 1) + 1:
                    raise ValueError(f'small exec starved: {result}')
                contenders = 2 if k in 'wC' else 1
                if mode == '--store-delay' and (blocked != contenders or not min(progress, idle, stale)):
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
