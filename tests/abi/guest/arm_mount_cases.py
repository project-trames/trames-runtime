# SPDX-License-Identifier: GPL-3.0-or-later
"""Run each native reference in a fresh private mount namespace and each Guest in a fresh VM."""
import argparse
from pathlib import Path
import subprocess
import tempfile

from arm_debian import LD, LIB, bundle, run, userspace


def native(args, k, cases, directories, private_net=False):
    with tempfile.TemporaryDirectory() as tmp:
        for name in directories:
            (Path(tmp) / name).mkdir()
        lib = args.root.resolve() / LIB
        command = ['unshare', *(['--net'] if private_net else []), '--mount', '--propagation', 'private', '--fork',
                   str(lib / LD), '--inhibit-cache', '--library-path', str(lib),
                   str(args.probe.resolve()), k]
        completed = subprocess.run(command, cwd=tmp, capture_output=True, timeout=8)
        if completed.returncode or completed.stdout or completed.stderr:
            raise ValueError(f'native {cases[k]}: {completed}')
        print('native', cases[k], flush=True)


def mount_cases(description, cases, reference, directories, *, private_net=False):
    parser = argparse.ArgumentParser(description=description)
    parser.add_argument('--native', action='store_true')
    parser.add_argument('runner', type=Path)
    parser.add_argument('root', type=Path)
    parser.add_argument('probe', type=Path)
    parser.add_argument('images', nargs='*', type=Path)
    args = parser.parse_args()
    if args.native:
        for k in reference:
            native(args, k, cases, directories, private_net)
    if not args.images:
        if not args.native:
            parser.error('provide at least one image or --native')
        return
    archive = userspace(args.root, (), (LD, 'libc.so.6'),
                        {'usr/bin/probe': args.probe.read_bytes()}, directories=directories)
    for image in args.images:
        print(image, flush=True)
        for k, name in cases.items():
            with tempfile.TemporaryDirectory() as tmp:
                path = Path(tmp)
                print('running', name, flush=True)
                ram = bundle(image, archive, ['/bin/probe', k], b'')
                result = run(args.runner, path / 'launch.ram', ram, b'', 0x4d350000,
                             (path / 'disk', str(8192)), '--store')
                count, _, posted, completed = result[4:8]
                if count or posted != completed:
                    raise ValueError(f'{name}: unexpected storage traffic {result}')
                print(name, *result, flush=True)
