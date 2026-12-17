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


def machine(binary):
    """Read e_machine from a little-endian ELF64 Debian executable."""
    header = binary.read(20)
    if len(header) == 20 and header[:6] == b'\x7fELF\x02\x01':
        arch = {62: 'amd64', 183: 'arm64'}.get(int.from_bytes(header[18:20], 'little'))
        if arch:
            return arch
    raise ValueError('expected an amd64 or arm64 Debian executable')


def executable_arch(path):
    with path.open('rb') as binary:
        return machine(binary)


def library_dir(amd64):
    return 'usr/lib/x86_64-linux-gnu' if amd64 else LIB


def userspace(root, programs, libs, files, *, directories=(), executables=(), amd64=False):
    lib = library_dir(amd64)
    loader = 'ld-linux-x86-64.so.2' if amd64 else LD
    data = io.BytesIO()
    with tarfile.open(fileobj=data, mode='w', format=tarfile.USTAR_FORMAT) as archive:
        def add(path, payload=b'', kind=tarfile.REGTYPE, link='', mode=0o755):
            entry = tarfile.TarInfo('./' + path)
            entry.type, entry.linkname, entry.mode = kind, link, mode
            entry.size = len(payload)
            archive.addfile(entry, io.BytesIO(payload))
        for directory in ('', 'usr', 'usr/bin', 'usr/lib', lib, 'dev', 'etc', 'tmp', *directories):
            add(directory, kind=tarfile.DIRTYPE)
        add('bin', kind=tarfile.SYMTYPE, link='usr/bin')
        add('lib', kind=tarfile.SYMTYPE, link='usr/lib')
        if 'dash' in programs:
            add('usr/bin/sh', kind=tarfile.SYMTYPE, link='dash')
        if amd64:
            add('lib64', kind=tarfile.SYMTYPE, link='usr/lib64')
            add('usr/lib64', kind=tarfile.DIRTYPE)
            add('usr/lib64/' + loader, kind=tarfile.SYMTYPE, link='../lib/x86_64-linux-gnu/' + loader)
        else:
            add('usr/lib/' + loader, kind=tarfile.SYMTYPE, link='aarch64-linux-gnu/' + loader)
        for name in programs:
            add('usr/bin/' + name, (root / 'usr/bin' / name).read_bytes())
        for path in executables:
            add(path, (root / path).read_bytes())
        for name in libs:
            if name == LD:
                name = loader
            add(lib + '/' + name, (root / lib / name).read_bytes())
        for path, payload in files.items():
            add(path, payload, mode=0o755 if path.startswith('usr/bin/') else 0o644)
    return data.getvalue()


def volume(root, probe):
    return userspace(root, PROGRAMS, (LD, 'libc.so.6', 'libtinfo.so.6'),
                     {'usr/bin/probe': probe.read_bytes(), 'sample': SAMPLE})


def check(args, folder, archive, cases, image=None):
    lib = args.root.resolve() / LIB
    loader = [str(lib / LD), '--inhibit-cache', '--library-path', str(lib)]
    for name, args_in, stdin, expected, status in cases:
        program, *argv = args_in
        env = ENV
        if name == 'abi':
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
            report = run(args.runner, folder / 'launch.ram', ram, expected, 0x4d350000 | status)
            print(name, *report, flush=True)


def main(cases=CASES):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--native', action='store_true')
    parser.add_argument('--credentials', action='store_true', help='run arm_credentials.c as the probe')
    parser.add_argument('runner', type=Path)
    parser.add_argument('root', type=Path)
    parser.add_argument('probe', type=Path)
    parser.add_argument('images', nargs='+', type=Path)
    args = parser.parse_args()
    native_cases = cases
    if args.credentials:
        # Only the private Guest starts as root. Never change host IDs.
        native_cases = [(name, ['probe', name], b'', b'', 0) for name in
                        ('query', 'capabilities', 'sharing')]
        cases = native_cases + [(name, ['probe', name], b'', b'', 0) for name in
                                ('groups', 'restrict', 'inspection', 'exec')]
    archive = volume(args.root, args.probe)
    with tempfile.TemporaryDirectory() as directory:
        folder = Path(directory)
        (folder / 'sample').write_bytes(SAMPLE)
        if args.native:
            check(args, folder, archive, native_cases)
        for image in args.images:
            print(image, flush=True)
            check(args, folder, archive, cases, image)


if __name__ == '__main__':
    main()
