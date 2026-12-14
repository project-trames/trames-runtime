#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Verify I/O handoff, completions on both sides of WFI, and teardown."""
import argparse
import io
from pathlib import Path
import tarfile
import tempfile
from arm_alpine import bundle, files, run


def check(runner, template, archive, temp, argc):
    path = temp / 'image.ram'
    store = (temp / 'disk', '8')
    early = argc == 4
    closing = argc == 3
    mode = '--store-early' if early else '--store-delay'
    ram = bundle(template, archive, ['/bin/wait'] + ['x'] * (argc - 1), b'')
    result = run(runner, path, ram, b'' if early else b'R',
                 0x4d350000 | (37 if closing else 0), store, mode)
    requests, _, parked, completed, blocked, progress, idle, stale, before = result[4:]
    print(template, argc, *result, flush=True)
    if early:
        valid = (requests, parked, completed, blocked) == (3, 2, 2, 0) and before > 0
    elif closing:
        valid = (requests, parked, completed, blocked) == (2, 2, 1, 0)
    elif argc == 5:
        valid = (requests, parked, completed, blocked) == (3, 2, 2, 0)
    elif argc == 6:
        valid = (requests, parked, completed, blocked) == (4, 3, 3, 1)
    elif argc == 7:
        valid = (requests, parked, completed, blocked) == (2, 2, 2, 0)
    else:
        valid = (requests, parked, completed, blocked) == (5, 3, 3, 1)
    if not early:
        valid = valid and progress >= 2 and idle >= 1 and stale >= 1
    if not valid:
        raise ValueError(f'bad I/O handoff {result}')
    ram = bundle(template, archive, ['/bin/busybox', 'cat', 'tmp/check'], b'')
    expected = {1: b'AB', 2: b'AB', 3: b'A', 4: b'A', 5: b'A', 6: b'B', 7: b''}
    out = run(runner, path, ram, expected[argc], 0x4d350000, store)
    if out[4] != 1 + int(bool(expected[argc])):
        raise ValueError(f'unexpected cold read count {out}')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('runner', type=Path)
    parser.add_argument('rootfs', type=Path)
    parser.add_argument('app', type=Path)
    parser.add_argument('images', type=Path, nargs='+')
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as directory:
        _, _, volume = files(args.rootfs, Path(directory))
    stream = io.BytesIO(volume)
    program = args.app.read_bytes()
    with tarfile.open(fileobj=stream, mode='a') as tar:
        entry = tarfile.TarInfo('./bin/wait')
        entry.mode = 0o755
        entry.size = len(program)
        tar.addfile(entry, io.BytesIO(program))
    for image in args.images:
        for scenario in range(1, 8):
            with tempfile.TemporaryDirectory() as work:
                check(args.runner.resolve(), image, stream.getvalue(), Path(work), scenario)
