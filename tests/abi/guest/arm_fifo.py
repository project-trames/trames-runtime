#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Compare FIFO open, data and lifetime on Linux, tmpfs and persistent Guest storage."""
import argparse
import io
from pathlib import Path
import tarfile
import tempfile

from arm_debian import LD, bundle, check, run, userspace

CASES = ('flags', 'rdwr', 'events', 'alias', 'replace', 'reader', 'writer',
         'interrupt', 'restart', 'disconnect', 'reuse', 'short', 'unlink', 'blocked', 'reservation')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--native', action='store_true')
    parser.add_argument('runner', type=Path)
    parser.add_argument('root', type=Path)
    parser.add_argument('probe', type=Path)
    parser.add_argument('images', nargs='+', type=Path)
    args = parser.parse_args()
    data = userspace(args.root, (), (LD, 'libc.so.6'), {'usr/bin/probe': args.probe.read_bytes()},
                     directories=('a', 'b'))
    stream = io.BytesIO(data)
    with tarfile.open(fileobj=stream, mode='a') as tar:
        item = tarfile.TarInfo('./queue')
        item.type, item.mode = tarfile.FIFOTYPE, 0o666
        tar.addfile(item)
    archive = stream.getvalue()
    if args.native:
        for case in CASES:
            with tempfile.TemporaryDirectory() as tmp:
                check(args, Path(tmp), archive, [(case, ['probe', 'native', case], b'', b'', 0)])
    for image in args.images:
        print(image, flush=True)
        for mount in ('ram', 'disk', 'special'):
            cases = CASES if mount != 'special' else ('bind', 'readonly', 'archive', 'namespace', 'notify', 'permissions')
            for case in cases:
                with tempfile.TemporaryDirectory() as tmp:
                    path = Path(tmp)
                    def boot(name):
                        print('running', mount, name, flush=True)
                        ram = bundle(image, archive, ['/bin/probe', mount, name], b'')
                        report = run(args.runner, path / 'launch.ram', ram, b'', 0x4d350000,
                                     (path / 'disk', '8192'), '--store')
                        if bool(report[4]) != (mount == 'disk') or report[6] != report[7]:
                            raise ValueError(report)
                        print(mount, name, *report, flush=True)
                    boot(case)
                    if mount == 'disk' and case == 'rdwr':
                        boot('reopen')


if __name__ == '__main__':
    main()
