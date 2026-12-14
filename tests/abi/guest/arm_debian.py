#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Debian arm64 userspace subset. Supply an extracted usr-merged tree."""
import argparse
import io
from pathlib import Path
import shlex
import subprocess
import tarfile
import tempfile

from arm_alpine import ENV, bundle, run

LIB = 'usr/lib/aarch64-linux-gnu'
LD = 'ld-linux-aarch64.so.1'
PROGRAMS = ('true', 'false', 'echo', 'cat', 'printf', 'dash', 'bash')
SAMPLE = b'A' * 4096 + b'B'
CASES = [
    ('true', ['true'], b'', b'', 0),
    ('false', ['false'], b'', b'', 1),
    ('args', ['echo', 'two words', 'HI'], b'', b'two words HI\n', 0),
    ('format', ['printf', '%04d:%s\\n', '17', 'debian'], b'', b'0017:debian\n', 0),
    ('input', ['cat'], b'input\n' * 128, b'input\n' * 128, 0),
    ('status', ['dash', '-c', '/bin/false; echo $?; /bin/true; exit 37'], b'', b'1\n', 37),
    ('pipeline', ['dash', '-c', '/bin/echo first; echo hello | /bin/cat'],
     b'', b'first\nhello\n', 0),
    ('reuse', ['dash', '-c', 'for i in 1 2 3 4 5 6; do /bin/echo "$i"; done'],
     b'', b'1\n2\n3\n4\n5\n6\n', 0),
    ('substitution', ['dash', '-c', 'x=$(/bin/echo "$LABEL"); echo "[$x]"'],
     b'', b'[trames]\n', 0),
    ('script', ['dash', '-s'], b'read x < sample; echo "${#x}"\n', b'4097\n', 0),
    ('bash', ['bash', '--norc', '--noprofile', '-c',
              '/bin/echo OK; echo bash | /bin/cat; /bin/false; echo $?'],
     b'', b'OK\nbash\n1\n', 0),
    ('abi', ['probe'], b'', b'', 0),
    # Cross the old one-page AT_RANDOM budget in a single boot.
    ('exec260', ['dash', '-c',
                 'i=0; while [ $i -lt 260 ]; do /bin/true || exit 7; i=$((i+1)); done; echo $i'],
     b'', b'260\n', 0),
]


def volume(root, probe):
    data = io.BytesIO()
    with tarfile.open(fileobj=data, mode='w', format=tarfile.USTAR_FORMAT) as archive:
        def add(path, payload=b'', kind=tarfile.REGTYPE, link='', mode=0o755):
            entry = tarfile.TarInfo('./' + path)
            entry.type, entry.linkname, entry.mode = kind, link, mode
            entry.size = len(payload)
            archive.addfile(entry, io.BytesIO(payload))
        for directory in ('', 'usr', 'usr/bin', 'usr/lib', LIB, 'dev', 'etc', 'tmp'):
            add(directory, kind=tarfile.DIRTYPE)
        for path, link in [('bin', 'usr/bin'), ('lib', 'usr/lib'), ('usr/bin/sh', 'dash'),
                           ('usr/lib/' + LD, 'aarch64-linux-gnu/' + LD)]:
            add(path, kind=tarfile.SYMTYPE, link=link)
        for name in PROGRAMS:
            add('usr/bin/' + name, (root / 'usr/bin' / name).read_bytes())
        for name in (LD, 'libc.so.6', 'libtinfo.so.6'):
            add(LIB + '/' + name, (root / LIB / name).read_bytes())
        add('usr/bin/probe', probe.read_bytes())
        add('sample', SAMPLE, mode=0o644)
    return data.getvalue()


def check(args, folder, archive, image=None):
    lib = args.root.resolve() / LIB
    loader = [str(lib / LD), '--inhibit-cache', '--library-path', str(lib)]
    for name, args_in, stdin, expected, status in CASES:
        program, *argv = args_in
        env = ENV
        if program == 'probe':
            env = {**ENV, 'GLIBC_TUNABLES': 'glibc.pthread.rseq=0'}
        if image is None:
            binary = args.root.resolve() / 'usr/bin'
            if '-c' in argv:
                for command in ('true', 'false', 'cat', 'echo'):
                    argv[-1] = argv[-1].replace('/bin/' + command,
                                                shlex.join([*loader, str(binary / command)]))
            exe = args.probe.resolve() if program == 'probe' else binary / program
            r = subprocess.run([*loader, exe, *argv], cwd=folder, env=env, input=stdin,
                               capture_output=True, timeout=8)
            if (r.returncode, r.stdout, r.stderr) != (status, expected, b''):
                raise ValueError(f'native {name}: {r}')
            print('native', name, flush=True)
        else:
            ram = bundle(image, archive, ['/bin/' + program, *argv], stdin, env)
            # Bash probes the name service cache over AF_UNIX; no sockets
            # in this profile yet. Keep that gap visible and confined here.
            report = run(args.runner, folder / 'launch.ram', ram, expected, 0x4d350000 | status,
                         expected_missing={198} if program == 'bash' else set())
            print(name, *report, flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--native', action='store_true')
    parser.add_argument('runner', type=Path)
    parser.add_argument('root', type=Path)
    parser.add_argument('probe', type=Path)
    parser.add_argument('images', nargs='+', type=Path)
    args = parser.parse_args()
    archive = volume(args.root, args.probe)
    with tempfile.TemporaryDirectory() as directory:
        folder = Path(directory)
        (folder / 'sample').write_bytes(SAMPLE)
        if args.native:
            check(args, folder, archive)
        for image in args.images:
            print(image, flush=True)
            check(args, folder, archive, image)


if __name__ == '__main__':
    main()
