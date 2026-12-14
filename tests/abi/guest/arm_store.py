#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Fresh VM, process and v4 owner for every step. No product paths."""
import argparse
from pathlib import Path
import subprocess
import tempfile
from arm_alpine import ENV, bundle, files, run


def check(runner, image, volume, temp, native=None):
    disk = temp / 'private'
    path = temp / 'launch.ram'

    def boot(name, argv, expected=b'', code=0, calls=None, budget=8192):
        if isinstance(argv, str):
            argv = ['/bin/sh', '-c', argv]
        else:
            argv = ['/bin/busybox', *argv]
        if native:
            if name in ('full', 'escape', 'cache-full', 'global-sync', 'volume-sync'):
                return  # Guest quota, immutable archive, or volume-wide sync
            # Keep real Linux I/O under the temporary working directory.
            args = [s.replace('/tmp', 'tmp').replace('/etc/', 'etc/') for s in argv[1:]]
            program = temp / Path(argv[0]).name
            result = subprocess.run([native, program, *args], env={**ENV, 'PWD': str(temp)},
                                    cwd=temp, capture_output=True, timeout=8)
            if (result.returncode, result.stdout, result.stderr) != (code, expected, b''):
                raise ValueError(f'native {name}: {result}')
            print('native', name, flush=True)
            return
        ram = bundle(image, volume, argv, b'')
        directory = []
        report = run(runner, path, ram, expected, 0x4d350000 | code, (disk, str(budget)), directory=directory)
        print(name, *report, *directory, flush=True)
        if not (disk / 'manifest').is_file() or (calls is not None and report[4] != calls + sum(directory)):
            raise ValueError(f'unexpected store state after {name}')

    boot('create', 'cd /tmp && echo alpine >note && read s <note && echo "$s"', b'alpine\n', calls=2)
    boot('restart', ['cat', '/tmp/note'], b'alpine\n', calls=1)
    boot('append', 'exec 3>>/tmp/note; echo linux >&3; echo arm >&3; exec 3>&-', calls=2)
    boot('after-append', ['cat', '/tmp/note'], b'alpine\nlinux\narm\n', calls=1)
    boot('truncate', 'echo x > /tmp/note', calls=2)
    boot('short', ['cat', '/tmp/note'], b'x\n', calls=1)
    boot('extend', ['truncate', '-s', '8', '/tmp/note'], calls=1)
    boot('zeros', ['cat', '/tmp/note'], b'x\n' + bytes(6), calls=1)
    boot('sync', ['sync', '/tmp/note'], calls=1)
    boot('full', 'echo refused >>/tmp/note', b'sh: write error: No space left on device\n', 1, calls=1, budget=8)
    boot('unchanged', ['cat', '/tmp/note'], b'x\n' + bytes(6), calls=1, budget=8)

    boot('cache-full', 'echo y >>/tmp/note; read s </tmp/note; echo "$s"',
         b'sh: write error: No space left on device\nx\n', calls=2, budget=8)
    boot('shrink', ['truncate', '-s', '2', '/tmp/note'], calls=1)
    boot('reclaim', 'echo ok >>/tmp/note; read a </tmp/note; echo "$a"', b'x\n', calls=2, budget=8)
    boot('recovered', ['cat', '/tmp/note'], b'x\nok\n', calls=1, budget=8)
    boot('two-files', 'cd /tmp; echo second >other; echo *', b'note other\n', calls=2)
    boot('enumerate', ['ls', '-1', '/tmp'], b'note\nother\n', calls=0)
    boot('both', ['cat', '/tmp/other', '/tmp/note'], b'second\nx\nok\n', calls=2)
    boot('data-sync', ['sync', '-d', '/tmp/note'], calls=1)
    boot('escape', 'echo bad > /tmp/../etc/alpine-release',
         b"/bin/sh: can't create /tmp/../etc/alpine-release: Read-only file system\n", 1, calls=0)
    boot('sparse', ['dd', 'if=/etc/alpine-release', 'of=/tmp/span', 'bs=8', 'seek=513',
                    'conv=notrunc,fsync', 'status=none'], calls=3)
    boot('sparse-tail', ['dd', 'if=/tmp/span', 'bs=8', 'skip=512', 'status=none'],
         bytes(8) + b'3.22.6\n', calls=1)

    boot('dir-sync', ['sync', '/tmp'], calls=1)
    boot('volume-sync', ['sync', '-f', '/tmp'], calls=1)
    boot('global-sync', ['sync'], calls=1)
    boot('private', 'umask 077; echo hidden >/tmp/private; umask', b'0077\n', calls=2)
    boot('mode', ['stat', '-c', '%a:%s', '/tmp/private'], b'600:7\n', calls=0)
    boot('final', ['cat', '/tmp/private'], b'hidden\n', calls=1)
    boot('rename', ['mv', '/tmp/note', '/tmp/moved'], calls=1)
    boot('after-rename', ['cat', '/tmp/moved'], b'x\nok\n', calls=1)
    boot('replace', ['mv', '-f', '/tmp/other', '/tmp/moved'], calls=1)
    boot('after-replace', ['cat', '/tmp/moved'], b'second\n', calls=1)
    boot('remove', ['rm', '/tmp/moved'], calls=1)
    boot('after-remove', ['ls', '-1', '/tmp'], b'private\nspan\n', calls=0)

    boot('subdirs', ['mkdir', '-p', '/tmp/work/sub'], calls=2)
    boot('populate', 'echo payload >/tmp/work/sub/file', calls=2)
    boot('hard-link', ['ln', '/tmp/work/sub/file', '/tmp/copy'], calls=1)
    boot('symlink', ['ln', '-s', 'sub/file', '/tmp/work/relative'], calls=1)
    boot('move-tree', ['mv', '/tmp/work', '/tmp/moved'], calls=1)
    boot('link-text', ['readlink', '/tmp/moved/relative'], b'sub/file\n', calls=0)
    boot('link-write', 'echo via >>/tmp/moved/relative', calls=1)
    boot('alias-data', ['cat', '/tmp/copy'], b'payload\nvia\n', calls=1)
    boot('alias-count', ['stat', '-c', '%h', '/tmp/copy'], b'2\n', calls=0)
    boot('recursive', ['rm', '-r', '/tmp/moved'], calls=4)
    boot('survivor', ['stat', '-c', '%h:%s', '/tmp/copy'], b'1:12\n', calls=0)
    boot('remove-alias', ['rm', '/tmp/copy'], calls=1)
    boot('clean-tree', ['ls', '-1', '/tmp'], b'private\nspan\n', calls=0)

    # The file is twice the cache capacity. Each dd transfer spans four
    # requests, while stat and a seek beyond EOF require no read.
    room = 1048576
    boot('grow', ['truncate', '-s', '262144', '/tmp/span'], calls=1, budget=room)
    boot('big-stat', ['stat', '-c', '%s', '/tmp/span'], b'262144\n', calls=0, budget=room)
    boot('copy', ['dd', 'if=/tmp/span', 'of=/tmp/big', 'bs=32768', 'status=none'],
         calls=65, budget=room)
    boot('compare', ['cmp', '/tmp/span', '/tmp/big'], calls=64, budget=room)
    boot('hot', ['cat', '/tmp/private', '/tmp/private'], b'hidden\nhidden\n', calls=1, budget=room)
    boot('cold-tail', ['dd', 'if=/tmp/big', 'bs=16', 'skip=16383', 'status=none'],
         bytes(16), calls=1, budget=room)
    boot('beyond', ['dd', 'if=/tmp/big', 'bs=16', 'skip=16384', 'status=none'],
         calls=0, budget=room)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--native', action='store_true')
    parser.add_argument('runner', type=Path)
    parser.add_argument('rootfs', type=Path)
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
    for template in args.images:
        with tempfile.TemporaryDirectory() as directory:
            folder = Path(directory)
            _, _, archive = files(args.rootfs, folder)
            print(template, flush=True)
            check(args.runner.resolve(), template, archive, folder)
