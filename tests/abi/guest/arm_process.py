#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Exercise external commands under the unmodified Alpine shell."""
import argparse
import io
import tarfile
from pathlib import Path
import subprocess
import tempfile
from arm_alpine import ENV, bundle, files, run

CASES = [
    ('status', '/bin/true; echo $?; /bin/false; echo $?', b'0\n1\n', 2, 2),
    ('private', 'v=old; (v=new; echo "$v"; exit 37); echo "$? $v"', b'new\n37 old\n', 1, 0),
    ('nested', """/bin/sh -c '/bin/cat etc/alpine-release; echo "$LABEL $1"' sh ok; echo done""",
     b'3.22.6\ntrames ok\ndone\n', 2, 2),
    ('recycle', 'for n in 1 2 3 4 5 6 7 8; do /bin/true || exit 4; done; echo ok', b'ok\n', 8, 8),
    ('offset', 'exec 3>/tmp/out; echo one >&3; /bin/echo two >&3; echo three >&3; exec 3>&-; '
               '/bin/cat /tmp/out; echo done', b'one\ntwo\nthree\ndone\n', 2, 2),
    ('cwd', '(cd /tmp; umask 077; /bin/echo private >child); /bin/cat tmp/child; echo done',
     b'private\ndone\n', 2, 2),
    ('background', '/bin/sleep 0.02 & p=$!; /bin/false; echo $?; wait "$p"; echo $?', b'1\n0\n', 2, 2),
    ('null', 'echo ignored >/dev/null; /bin/cat /dev/null; echo ok', b'ok\n', 1, 1),
    ('replace', 'exec /bin/echo "$LABEL" replaced', b'trames replaced\n', 0, 1),
]


def check(runner, image, volume, temp, native=None):
    for name, script, expected, births, execs in CASES:
        if native:
            for cmd in ('true', 'false', 'cat', 'echo', 'sleep', 'sh'):
                script = script.replace('/bin/' + cmd, f'{native} {temp}/busybox {cmd}')
            script = script.replace('/tmp/out', 'tmp/out').replace('cd /tmp;', 'cd tmp;')
            result = subprocess.run([native, temp / 'sh', '-c', script],
                                    env={**ENV, 'PWD': str(temp)}, cwd=temp,
                                    capture_output=True, timeout=5)
            if (result.returncode, result.stdout, result.stderr) != (0, expected, b''):
                raise ValueError(f'native {name}: {result}')
            print('native', name, flush=True)
            continue
        ram = bundle(image, volume, ['/bin/sh', '-c', script], b'')
        report = run(runner, temp / 'launch.ram', ram, expected, 0x4d350000,
                     (temp / 'private', '8192'), process=True)
        print(name, *report, flush=True)
        forked, replaced, parked, reaped, switches = report
        if (forked, replaced, reaped) != (births, execs, births) or switches < births + bool(births):
            raise ValueError(name)


def probe(runner, image, volume, folder, program, native=None):
    broken = b'bad executable'
    if native:
        (folder / 'bin').mkdir()
        for file, data in ((folder / 'bin/broken', broken), (folder / 'probe', program)):
            file.write_bytes(data)
            file.chmod(0o700)
        subprocess.run([native, folder / 'probe'], cwd=folder, check=True, timeout=5)
        print('native probe', flush=True)
        return
    stream = io.BytesIO(volume)
    with tarfile.open(fileobj=stream, mode='a') as tar:
        for name, data in [('probe', program), ('broken', broken)]:
            entry = tarfile.TarInfo('./bin/' + name)
            entry.mode = 0o755
            entry.size = len(data)
            tar.addfile(entry, io.BytesIO(data))
    ram = bundle(image, stream.getvalue(), ['/bin/probe'], b'')
    report = run(runner, folder / 'probe.ram', ram, b'', 0x4d350000,
                 (folder / 'private', '8192'), process=True)
    print('probe', *report, flush=True)
    if report[:2] != (1, 0) or report[3] != 1:
        raise ValueError(report)
    ram = bundle(image, stream.getvalue(), ['/bin/probe', 'replace'], b'')
    report = run(runner, folder / 'probe.ram', ram, b'', 0x4d350000,
                 (folder / 'private', '8192'), process=True, child_signal=11)
    print('capacity', *report, flush=True)
    if report[:2] != (16, 1) or report[3] != 16:
        raise ValueError(report)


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
            probe(None, None, archive, folder, args.program.read_bytes(), loader)
            check(None, None, archive, folder, loader)
    for template in args.images:
        with tempfile.TemporaryDirectory() as directory:
            folder = Path(directory)
            _, _, archive = files(args.rootfs, folder)
            print(template, flush=True)
            probe(args.runner.resolve(), template, archive, folder, args.program.read_bytes())
            check(args.runner.resolve(), template, archive, folder)
