#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Targeted storage ABI control, separate from the unmodified distribution runs."""
import argparse
import io
from pathlib import Path
import subprocess
import tarfile
import tempfile
from arm_alpine import INTERP, bundle, files, run


def probe(runner, template, archive, app, temp):
    stream = io.BytesIO(archive)
    with tarfile.open(fileobj=stream, mode='a') as tar:
        entry = tarfile.TarInfo('./bin/probe')
        entry.mode = 0o755
        entry.size = len(app)
        tar.addfile(entry, io.BytesIO(app))
    path = temp / 'image.ram'
    store = (temp / 'disk', '8')
    for argv, count in [(['/bin/probe'], 6), (['/bin/busybox', 'cat', 'tmp/check'], 0)]:
        ram = bundle(template, stream.getvalue(), argv, b'')
        result = run(runner, path, ram, b'aXc\0\n', 0x4d350000, store)
        if result[4] != count:
            raise ValueError(f'expected {count} transfers, got {result}')
        print(template, argv, *result, flush=True)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--native', action='store_true')
    parser.add_argument('runner', type=Path)
    parser.add_argument('rootfs', type=Path)
    parser.add_argument('app', type=Path)
    parser.add_argument('images', type=Path, nargs='+')
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as directory:
        folder = Path(directory)
        binaries, _, volume = files(args.rootfs, folder)
        program = args.app.read_bytes()
        if args.native:
            (folder / 'tmp').mkdir()
            loader = folder / Path(INTERP).name
            loader.write_bytes(binaries[1])
            loader.chmod(0o700)
            executable = folder / 'probe'
            executable.write_bytes(program)
            executable.chmod(0o700)
            proc = subprocess.run([loader, executable], cwd=folder, capture_output=True, timeout=5)
            if (proc.returncode, proc.stdout, proc.stderr) != (0, b'aXc\0\n', b''):
                raise ValueError(proc)
            print('native probe passed', flush=True)
        for image in args.images:
            with tempfile.TemporaryDirectory() as work:
                probe(args.runner.resolve(), image, volume, program, Path(work))
