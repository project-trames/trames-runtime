#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Anonymous shmem creation, seals, mapping lifetime and descriptor passing."""
import argparse
import os
from pathlib import Path
import subprocess
import tempfile

from arm_debian import LD, LIB, bundle, run, userspace

CASES = {'g': 'large-shared', 'h': 'grant-pressure', 'b': 'basic', 'e': 'errors', 's': 'size', 'm': 'mappings', 'x': 'exec',
         'f': 'fork', 'p': 'rights', 'l': 'lifetime', 'i': 'notify', 'c': 'copy',
         't': 'mount-slots', 'q': 'reclaim', 'u': 'launch', 'w': 'save', 'r': 'cold-name'}


def native(args, k, cases=CASES):
    with tempfile.TemporaryDirectory() as tmp:
        (Path(tmp) / 'tmp').mkdir()
        lib = args.root.resolve() / LIB
        command = [str(lib / LD), '--inhibit-cache', '--library-path', str(lib),
                   str(args.probe.resolve()), k]
        completed = subprocess.run(command, cwd=tmp, capture_output=True, timeout=8)
        if completed.returncode or completed.stdout or completed.stderr:
            raise ValueError(f'native {cases[k]}: {completed}')
        print('native', cases[k], flush=True)


def grants(args, image, archive):
    # Exercise the low range, the first possible high tail, and the
    # boundary where the read-only archive leaves no space for a grant.
    for size in ('2', '2050', '0', '3', '-2', '36864'):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp)
            ram, disk = path / 'launch.ram', path / 'disk'
            case = 'h' if size == '2' else 'g'
            image_data = bundle(image, archive, ['/bin/probe', case], b'')
            # A forged launch record must never choose the grant.
            image_data[0x11f0a8:0x11f0b0] = (1 << 30).to_bytes(8, 'little')
            image_data[0x11f0f0:0x11f0f8] = b'\xff' * 8
            ram.write_bytes(image_data)
            result = subprocess.run([args.runner, ram, '--store', disk, str(1 << 20)],
                                    capture_output=True, timeout=10,
                                    env=dict(os.environ, TRAMES_GUEST_FILE_MIB=size))
            if size in ('2', '2050'):
                if (result.returncode or b'RESULT 0x4d350000 ' not in result.stdout
                        or b'FAULT 0 0 0\n' not in result.stdout or b'CHILD_FAULT' in result.stdout):
                    raise ValueError(result)
                print('grant', size, CASES[case], flush=True)
            elif result.returncode != 2 or disk.exists():
                raise ValueError(('accepted invalid grant', size))
            else:
                print('invalid grant rejected', size, flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--grants', action='store_true')
    parser.add_argument('--native', action='store_true')
    parser.add_argument('runner', type=Path)
    parser.add_argument('root', type=Path)
    parser.add_argument('probe', type=Path)
    parser.add_argument('images', nargs='+', type=Path)
    args = parser.parse_args()
    archive = userspace(args.root, (), (LD, 'libc.so.6'),
                        {'usr/bin/probe': args.probe.read_bytes()}, directories=('a',))
    if args.native:
        for k in 'besmxfpicg':
            native(args, k)
    for image in args.images:
        print(image, flush=True)
        if args.grants:
            grants(args, image, archive)
        for scenario in (*'gbesmxfpicltqu', 'wr'):
            with tempfile.TemporaryDirectory() as tmp:
                path = Path(tmp)
                for k in scenario:
                    local = k not in 'wr'
                    name = ('local-' if local else 'volume-') + CASES[k]
                    print('running', name, flush=True)
                    ram = bundle(image, archive, ['/bin/probe', k], b'')
                    reads = [] if k == 'r' else None
                    directory = []
                    result = run(args.runner, path / 'launch.ram', ram, b'', 0x4d350000,
                                 (path / 'disk', str(1024 * 1024)),
                                 '--store-audit' if reads is not None else '--store',
                                 directory=directory, reads=reads)
                    count, _, posted, completed = result[4:8]
                    if local != (count == 0) or posted != completed:
                        raise ValueError(f'{name}: unexpected storage traffic {result}')
                    # The name crosses two cold blocks. Only metadata and reads are posted.
                    if reads is not None and (count != sum(directory) + 2 or len(set(reads)) != 2
                                              or sorted(pos for _, pos in reads) != [0, 8192]):
                        raise ValueError(f'unexpected cold transfer {directory} {reads} {result}')
                    print(name, *result, flush=True)


if __name__ == '__main__':
    main()
