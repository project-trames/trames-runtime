#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Alpine ash pipelines and anonymous pipe ABI under HVF and KVM."""
import argparse
import io
import tarfile
from pathlib import Path
import subprocess
import tempfile
from arm_alpine import ENV, bundle, files, run

CASES = [
    ('builtin', 'echo hello | /bin/cat; echo $?', b'hello\n0\n'),
    ('archive', '/bin/cat etc/alpine-release | /usr/bin/wc -c', b'7\n'),
    ('three', 'echo hello | /usr/bin/tr a-z A-Z | /bin/cat', b'HELLO\n'),
    ('substitution', 'text=$(/bin/cat etc/alpine-release); echo "[$text]"', b'[3.22.6]\n'),
    ('redirect', 'echo data | /bin/cat >/tmp/out; /bin/cat /tmp/out', b'data\n'),
    ('repeat', 'for i in 1 2 3 4 5 6 7 8; do echo "$i" | /bin/cat; done', b'1\n2\n3\n4\n5\n6\n7\n8\n'),
    ('flow', '/usr/bin/seq 1 40000 | /usr/bin/wc -l', b'40000\n'),
    ('broken', 'set -o pipefail; /usr/bin/yes x | /usr/bin/head -n 1; echo $?', b'x\n141\n'),
]


def check(runner, image, volume, temp, native=None):
    for name, script, expected in CASES:
        if native:
            for cmd in ('/bin/cat', '/usr/bin/tr', '/usr/bin/wc', '/usr/bin/seq',
                        '/usr/bin/yes', '/usr/bin/head'):
                script = script.replace(cmd, f'{native} {temp}/busybox {Path(cmd).name}')
            result = subprocess.run([native, temp / 'sh', '-c', script.replace('/tmp/out', 'tmp/out')],
                                    env={**ENV, 'PWD': str(temp)}, cwd=temp,
                                    capture_output=True, timeout=5)
            if (result.returncode, result.stdout, result.stderr) != (0, expected, b''):
                raise ValueError(f'native {name}: {result}')
            print('native', name, flush=True)
            continue
        ram = bundle(image, volume, ['/bin/sh', '-c', script], b'')
        print(name, end=' ', flush=True)
        report = run(runner, temp / 'launch.ram', ram, expected, 0x4d350000,
                     (temp / 'private', '8192'), process=True)
        print(*report, flush=True)
        if report[0] == 0 or report[0] != report[3]:
            raise ValueError(report)


def probe(runner, image, archive, folder, program, native=None):
    if native:
        path = folder / 'probe'
        path.write_bytes(program)
        path.chmod(0o700)
    else:
        stream = io.BytesIO(archive)
        with tarfile.open(fileobj=stream, mode='a') as tar:
            entry = tarfile.TarInfo('./bin/probe')
            entry.mode = 0o755
            entry.size = len(program)
            tar.addfile(entry, io.BytesIO(program))
    cases = ['flags', 'backpressure', 'sigpipe', 'timeout', 'interrupt', 'restart',
             'poll-mask', 'reuse', 'sendfile']
    if not native:
        cases.extend(['limits', 'cloexec'])
    for i, name in enumerate(cases):
        argv = ['arg'] * i
        print('native' if native else 'guest', name, end=' ', flush=True)
        if native:
            subprocess.run([native, path, *argv], cwd=folder, check=True, timeout=5)
            print('ok', flush=True)
        else:
            ram = bundle(image, stream.getvalue(), ['/bin/probe', *argv], b'')
            result = run(runner, folder / 'probe.ram', ram, b'', 0x4d350000,
                         (folder / 'private', '8192'), process=True)
            print(*result, flush=True)
            if result[1] != int(name == 'cloexec'):
                raise ValueError(result)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--native', action='store_true')
    parser.add_argument('runner', type=Path)
    parser.add_argument('rootfs', type=Path)
    parser.add_argument('program', type=Path)
    parser.add_argument('images', type=Path, nargs='+')
    args = parser.parse_args()
    if args.native:
        with tempfile.TemporaryDirectory() as directory:
            folder = Path(directory)
            binaries, _, archive = files(args.rootfs, folder)
            (folder / 'tmp').mkdir()
            loader = folder / 'ld-musl-aarch64.so.1'
            app = folder / 'busybox'
            for path, data in zip((app, loader), binaries):
                path.write_bytes(data)
                path.chmod(0o700)
            (folder / 'sh').symlink_to(app)
            check(None, None, archive, folder, loader)
            probe(None, None, archive, folder, args.program.read_bytes(), loader)
    for template in args.images:
        with tempfile.TemporaryDirectory() as directory:
            folder = Path(directory)
            _, _, archive = files(args.rootfs, folder)
            print(template, flush=True)
            check(args.runner.resolve(), template, archive, folder)
            probe(args.runner.resolve(), template, archive, folder, args.program.read_bytes())
