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
        # Two cold blocks, three writes, three resizes, two unlinks
        # and one create/write pair after the descriptors are closed.
        'A': ('file-mapping', 2 + 3 + 3 + 2 + 2),
        'B': ('mapping-rollback', 4),
        'C': ('mapping-write-race', 4),
        'D': ('install-sparse', 9),
        'E': ('sparse-mapping', 5),
        'F': ('partial-vectors', 5 + 2),
        'G': ('cold-code', 1),
        'H': ('unlinked-fault', 3 + 3),
        'I': ('populate-pages', 3),
        'J': ('shared-fault', 1),
        'K': ('failed-fault', 3),
        'L': ('no-access', 0),
        'M': ('replace-pending', 1),
        'N': ('socket-short', 1),
        'O': ('socket-vectors', 4),
        'P': ('socket-rights', 4),
        'Q': ('socket-lengths', 6),
        'R': ('socket-fault', 1),
        'S': ('socket-prefix', 2),
        'T': ('socket-rejected', 0),
        'U': ('socket-metadata', 2),
        'V': ('socket-replace', 1),
        'W': ('socket-partial', 1),
        'X': ('socket-room', 1),
        'Y': ('socket-address', 3),
        'Z': ('socket-compete', 1),
        '0': ('event-short', 1),
        '1': ('event-empty', 0),
        '2': ('event-vectors', 5),
        '3': ('event-signals', 3),
        '4': ('event-edges', 3),
        '5': ('event-failure', 5),
        '6': ('event-terminal', 4),
        '7': ('event-ppoll', 1),
        '8': ('event-operand', 0),
        '9': ('event-replace', 1),
        '+': ('event-pselect', 1),
        '-': ('event-streams', 3),
    }
    groups = ['abcdeffgh' if image else 'abcdefgh', 'j', 'aA']
    if image:
        groups += ['i', 'B', 'aC', 'kl', 'mn', 'okwpqvturs', 'oxyz']
    groups += ['DEFGIJKLMH' if image else 'DEFGILH']
    groups += ['DNOPQRSTUVWXYZ' if image else 'DNOPQTUY']
    groups += ['D0123456789+-' if image else 'D01234']
    expected_blocks = {
        'I': [0, 1, 2],
        'N': [0], 'O': [0, 128, 256, 384], 'P': [0, 128, 255, 256],
        'Q': [0, 1, 128, 129, 256, 384], 'T': [], 'U': [1, 2], 'X': [0],
        'Y': [0, 1, 256], '0': [0], '1': [], '2': [0, 2, 128, 256, 384],
        '3': [0, 1, 384], '4': [0, 1, 2], '7': [0], '8': [], '+': [0],
        '-': [0, 128, 256],
    }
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
                audit = None
                if k in 'yzEL' or k in expected_blocks:
                    mode, audit = '--store-audit', []
                if k == '6':
                    mode = '--tty-store'
                if k in 'KRSW5':
                    mode = '--store-fail-read'
                if k in 'wCJMVZ9':
                    mode = '--store-delay'
                if k == 'f':
                    mode = '--store-early' if group[i-1] == k else '--store-delay'
                    label += mode
                print('running', label, flush=True)
                stdin, stdout = (b'ok\n', b'C' + bytes(4091)) if k == '-' else (b'', b'')
                ram = bundle(image, archive, ['/bin/probe', k], stdin)
                limit = 8192 if k == 'i' else (12 if 'x' in group else 8) << 20
                store = (folder / 'disk', str(limit))
                directory = []
                # The rollback case needs room for four but not five
                # 27 MiB mappings. Give only that VM a bounded grant.
                result = run(args.runner, folder / 'image.ram', ram, stdout, 0x4d350000, store, mode,
                             file_mib=128 if k == 'B' else None,
                             directory=directory, reads=audit,
                             terminal=(b'ok\r\x04', b'ok\r\nC' + bytes(2045)) if k == '6' else None)
                lookups = 0 if k in 'aijmoBD8' or k == 'k' and i == 0 else (
                    4 if k in 'yz' else 3 if k in 'vA' else 2 if k in 'dfgpqsuwxCFH' else 1)
                # Bash checks the link count of its working directory.
                if directory != [lookups, 0, int(k in 'pquvyz')]:
                    raise ValueError(f'{label} unexpected namespace requests {directory}')
                if k == 'E' and sorted(audit) != [(0, block * 8192) for block in (0, 128, 256, 384, 511)]:
                    raise ValueError(f'unexpected sparse offsets {audit}')
                if k in expected_blocks and sorted(audit) != [(0, b * 8192) for b in expected_blocks[k]]:
                    raise ValueError(f'{label} unexpected block reads {audit}')
                if k == 'L' and audit:
                    raise ValueError(f'protected mapping read {audit}')
                if k in 'yz':
                    # bash and its interpreter are opened first. Both
                    # dependency handles must read distinct partial sets.
                    counts = [sum(handle == i for handle, _ in audit) for i in range(4)]
                    print('blocks', label, *counts, flush=True)
                    if (len(audit) != len(set(audit)) or sum(counts) != len(audit)
                            or any(pos % 8192 for _, pos in audit)
                            or counts[:2] != [elf_blocks(bash), elf_blocks(ld)]
                            or not min(counts[2:]) or sum(counts[2:]) >= lib_blocks):
                        raise ValueError(f'unexpected ELF reads {counts}')
                    expected = len(audit)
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
                contenders = 2 if k in 'wC' else int(k not in 'MVZ9')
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
