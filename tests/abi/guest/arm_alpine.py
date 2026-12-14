#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Run the distribution's unmodified BusyBox and musl on native Linux and ARM Guest."""
import argparse
import hashlib
from pathlib import Path
import re
import struct
import subprocess
import tarfile
import tempfile

INTERP = '/lib/ld-musl-aarch64.so.1'
MIB = 1 << 20
ENV = {'HOME': '/', 'PATH': '/bin:/usr/bin', 'PWD': '/', 'LABEL': 'trames'}
CASES = [
    ('args', ['/bin/sh', '-c', 'echo "$LABEL $0 $# $1 $2 $((6*7))"; exit 37',
              'demo', 'one', 'two words'], b'', b'trames demo 2 one two words 42\n', 37),
    ('script', ['/bin/sh', '-s', 'a', 'b'],
     b'printf "params %s %s %s %s\\n" "$#" "$1" "$2" "$HOME"\n'
     + b'# a comment to span several input pages\n' * 256
     + b'n=0; for x in 7 8 9; do n=$((n+x)); done; echo "sum $n"\n',
     b'params 2 a b /\nsum 24\n', 0),
    ('read', ['/bin/sh', '-c', 'while read -r a b; do printf "%s=%s\\n" "$a" "$b"; done'],
     b'first red\nsecond green blue\n', b'first=red\nsecond=green blue\n', 0),
    ('loop', ['/bin/sh', '-c',
              'i=0; s=0; while [ "$i" -lt 100 ]; do i=$((i+1)); s=$((s+i)); done; '
              'case "$s" in 5050) echo ok;; *) exit 9;; esac'], b'', b'ok\n', 0),
    ('printf', ['/bin/busybox', 'printf', '%04d:%s\\n', '17', 'alpine'], b'', b'0017:alpine\n', 0),
    ('sleep', ['/bin/busybox', 'sleep', '0.01'], b'', b'', 0),
]


def files(rootfs):
    with tarfile.open(rootfs) as archive:
        if archive.getmember('./bin/sh').linkname not in ('/bin/busybox', 'busybox'):
            raise ValueError('not a BusyBox shell')
        binaries = []
        for path in ('/bin/busybox', INTERP):
            item = archive.getmember('.' + path)
            if not item.isreg() or not 0 < item.size <= MIB:
                raise ValueError(f'invalid {path}')
            data = archive.extractfile(item).read()
            print(path, len(data), hashlib.sha256(data).hexdigest(), flush=True)
            binaries.append(data)
        return binaries


def native(temp, binaries):
    app, loader = temp / 'busybox', temp / 'ld-musl-aarch64.so.1'
    for file, data in zip((app, loader), binaries):
        file.write_bytes(data)
        file.chmod(0o700)
    (temp / 'sh').symlink_to(app)
    for name, argv, stdin, expected, code in CASES:
        # Invoke this distribution's own loader, independent of the host libc.
        result = subprocess.run([loader, temp / Path(argv[0]).name, *argv[1:]], env=ENV,
                                input=stdin, capture_output=True, timeout=5)
        if (result.returncode, result.stdout, result.stderr) != (code, expected, b''):
            raise ValueError(f'native {name}: {result}')
        print('native', name, code, result.stdout, flush=True)


def bundle(image, binaries, argv, stdin):
    ram = bytearray(image.read_bytes())
    if len(ram) != 4 * MIB:
        raise ValueError('expected ARM boot template')
    ram[0x11f000:0x170000] = bytes(0x51000)
    ram.extend(bytes(2 * MIB))
    # Immutable file input at EL1 VA 8 MiB, distinct from the writable
    # frame pool's alias at 4 MiB and terminal MMIO at 6 MiB.
    struct.pack_into('<Q', ram, 0x3020, 0x400000 | (3 << 53) | 0x781)
    env = [f'{k}={v}' for k, v in ENV.items()]
    strings = b''.join(s.encode() + b'\0' for s in argv + env)
    if len(strings) > 4096 or len(stdin) > 65536:
        raise ValueError('launch data too large')
    app, ld = binaries
    struct.pack_into('<6Q', ram, 0x11f050, len(app), len(ld), len(argv), len(env), len(strings), len(INTERP))
    struct.pack_into('<Q', ram, 0x11f090, len(stdin))
    for start, data in [(4 * MIB, app), (5 * MIB, ld), (0x120000, strings),
                        (0x121000, INTERP.encode()), (0x122000, stdin)]:
        ram[start:start+len(data)] = data
    return ram


def run(runner, path, ram, expected, code):
    path.write_bytes(ram)
    result = subprocess.run([runner, path, '--exec'], capture_output=True, text=True, timeout=8)
    out = result.stdout
    if result.returncode or 'FAULT 0 0 0\n' not in out:
        raise ValueError(result)
    status, calls, faults, stack, ns = (int(v, 0) for v in re.search(r'^RESULT (.*)$', out, re.M)[1].split())
    output = bytes.fromhex(re.search(r'^OUTPUT (.*)$', out, re.M)[1])
    missing = set(map(int, re.search(r'^ENOSYS(.*)$', out, re.M)[1].split()))
    if ((status, output) != (code, expected) or not 0 < stack < 65536
            or not missing <= {17, 79, 160}):
        raise ValueError(f'unexpected result {result}')
    return calls, faults, stack, ns, sorted(missing)


def guest(runner, temp, image, binaries):
    print(image, flush=True)
    path = temp / 'launch.ram'
    for name, argv, stdin, expected, code in CASES:
        ram = bundle(image, binaries, argv, stdin)
        report = run(runner, path, ram, expected, 0x4d350000 | code)
        if not report[0] or (name == 'sleep' and report[3] < 10000000):
            raise ValueError(f'bad {name} result: {report}')
        print('guest', name, code, expected, *report, flush=True)
    # Invalid metadata must terminate before the first EL0 call.
    bad = [
        ('oversize', 0x11f050, '<Q', MIB + 1, 0xe011),
        ('wrong interpreter', 0x121001, 'B', 0, 0xe013),
        ('wrong machine', 5 * MIB + 18, '<H', 62, 0xe012),
        ('missing string', 0x11f060, '<Q', len(argv) + 1, 0xe018),
        ('oversize input', 0x11f090, '<Q', 65537, 0xe019),
    ]
    phoff = struct.unpack_from('<Q', binaries[0], 32)[0]
    count = struct.unpack_from('<H', binaries[0], 56)[0]
    load = next(i for i in range(phoff, phoff + count * 56, 56)
                if struct.unpack_from('<I', binaries[0], i)[0] == 1)
    bad.append(('writable code', 4 * MIB + load + 4, '<I', 7, 0xe015))
    for name, offset, fmt, value, code in bad:
        altered = ram.copy()
        struct.pack_into(fmt, altered, offset, value)
        if run(runner, path, altered, b'', code)[0]:
            raise ValueError(f'entered userspace on {name}')
    print('rejected', len(bad), flush=True)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--native', action='store_true', help='also run the trusted binaries on AArch64 Linux')
    parser.add_argument('runner', type=Path)
    parser.add_argument('rootfs', type=Path)
    parser.add_argument('images', type=Path, nargs='+')
    args = parser.parse_args()
    fileset = files(args.rootfs)
    with tempfile.TemporaryDirectory() as directory:
        temp = Path(directory)
        if args.native:
            native(temp, fileset)
        for template in args.images:
            guest(args.runner.resolve(), temp, template, fileset)
