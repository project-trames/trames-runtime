#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Run the distribution's unmodified BusyBox and musl on native Linux and ARM Guest."""
import argparse
import gzip
import hashlib
import os
from pathlib import Path
import re
import struct
import subprocess
import tarfile
import tempfile

from arm_layout import RAM, TEXT, TEXT_IPA

INTERP = '/lib/ld-musl-aarch64.so.1'
MIB = 1 << 20
ARCHIVE_BASE = 28 << 30
MAX_VOLUME = (1 << 36) - ARCHIVE_BASE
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
    ('redirect', ['/bin/sh', '-c', 'read version < etc/alpine-release; read input; echo "$version:$input"'],
     b'after\n', b'3.22.6:after\n', 0),
    ('source', ['/bin/sh', '-c', '. ./etc/os-release; echo "$ID $VERSION_ID"'], b'', b'alpine 3.22.6\n', 0),
    ('cwd', ['/bin/sh', '-c', 'cd -P etc && [ -f alpine-release ] && [ -L os-release ] && '
             'cd -P ../usr/lib && echo "${PWD##*/}"'], b'', b'lib\n', 0),
    ('aliases', ['/bin/sh', '-c', 'exec 3< etc/os-release; read a <&3; read b <&3; exec 3<&-; '
                 'echo "$a $b"'], b'', b'NAME="Alpine Linux" ID=alpine\n', 0),
    ('list', ['/bin/busybox', 'ls', '-1', 'etc/profile.d'], b'',
     b'20locale.sh\nREADME\ncolor_prompt.sh.disabled\n', 0),
    ('glob', ['/bin/sh', '-c', 'echo etc/profile.d/*.sh'], b'', b'etc/profile.d/20locale.sh\n', 0),
    ('cat', ['/bin/busybox', 'cat', 'etc/alpine-release'], b'', b'3.22.6\n', 0),
    ('link', ['/bin/busybox', 'readlink', 'etc/os-release'], b'', b'../usr/lib/os-release\n', 0),
    ('uname', ['/bin/busybox', 'uname', '-sm'], b'', b'Linux aarch64\n', 0),
    ('sleep', ['/bin/busybox', 'sleep', '0.01'], b'', b'', 0),
]


def files(rootfs, temp, interp=INTERP):
    with tarfile.open(rootfs) as archive:
        if archive.getmember('./bin/sh').linkname not in ('/bin/busybox', 'busybox'):
            raise ValueError('not a BusyBox shell')
        binaries = []
        for path in ('/bin/busybox', interp):
            item = archive.getmember('.' + path)
            if not item.isreg() or not 0 < item.size <= MIB:
                raise ValueError(f'invalid {path}')
            data = archive.extractfile(item).read()
            print(path, len(data), hashlib.sha256(data).hexdigest(), flush=True)
            binaries.append(data)
        for path in ('etc/alpine-release', 'usr/lib/os-release', 'etc/profile.d/20locale.sh',
                     'etc/profile.d/README', 'etc/profile.d/color_prompt.sh.disabled'):
            dest = temp / path
            dest.parent.mkdir(parents=True, exist_ok=True)
            dest.write_bytes(archive.extractfile('./' + path).read())
        target = archive.getmember('./etc/os-release').linkname
        if target != '../usr/lib/os-release':
            raise ValueError('unexpected relative link')
        (temp / 'etc/os-release').symlink_to(target)
        offsets = [archive.getmember('.' + path).offset_data for path in ('/bin/busybox', interp)]
        offsets.append(archive.getmember('./bin/sh').offset)
    with gzip.open(rootfs, 'rb') as stream:
        volume = bytearray()
        while chunk := stream.read(MIB):
            if len(volume) + len(chunk) > MAX_VOLUME:
                raise ValueError('oversized archive')
            volume.extend(chunk)
    volume = bytes(volume)
    return binaries, offsets, volume


def distribution_cases(amd64=False):
    for name, argv, stdin, expected, code in CASES:
        if amd64 and name == 'uname':
            expected = b'Linux x86_64\n'
        yield name, argv, stdin, expected, code


def native(temp, binaries, amd64=False):
    app, loader = temp / 'busybox', temp / ('ld-musl-x86_64.so.1' if amd64 else 'ld-musl-aarch64.so.1')
    for file, data in zip((app, loader), binaries):
        file.write_bytes(data)
        file.chmod(0o700)
    (temp / 'sh').symlink_to(app)
    for name, argv, stdin, expected, code in distribution_cases(amd64):
        # Invoke this distribution's own loader, independent of the host libc.
        result = subprocess.run([loader, temp / Path(argv[0]).name, *argv[1:]], env=ENV, cwd=temp,
                                input=stdin, capture_output=True, timeout=5)
        if (result.returncode, result.stdout, result.stderr) != (code, expected, b''):
            raise ValueError(f'native {name}: {result}')
        print('native', name, code, result.stdout, flush=True)


def boot_header(image, length, argv, stdin, environ=ENV, *, store_mount=None):
    """Build the mutable launch prefix and optional vector bytes after the archive."""
    ram = bytearray(image.read_bytes())
    if len(ram) != RAM:
        raise ValueError('expected ARM boot template')
    # Preserve the kernel's archive ABI tag, including on old templates.
    ram[0x11f000:0x11f0d8] = bytes(0xd8)
    ram[0x11f0e0:0x170000] = bytes(0x51000 - 0xe0)
    # Private EL1 cache and fixed storage transfer windows. Static ELF
    # launches still map their entire boot input read-only.
    for address in range(0x134000, 0x170000, 4096):
        struct.pack_into('<Q', ram, 0x4000 + address // 4096 * 8, address | (3 << 53) | 0x703)
    # Read-only, executable EL0 rt_sigreturn fallback for handlers
    # without SA_RESTORER. mov x8, #139 followed by svc #0.
    struct.pack_into('<II', ram, 0x1d0000, 0xd2801168, 0xd4000001)
    struct.pack_into('<Q', ram, 0x4000 + 0x1d0 * 8, (1 << 53) | 0x1d07c3)
    if not 0 <= length <= MAX_VOLUME:
        raise ValueError('archive exceeds the EL1 window')
    env = [f'{k}={v}' for k, v in environ.items()]
    strings = b''.join(s.encode() + b'\0' for s in argv + env)
    tail = strings if len(strings) > 4096 else b''
    name = argv[0].encode()
    if len(name) >= 4096 or length + len(tail) > MAX_VOLUME or len(stdin) > 65536:
        raise ValueError('launch data too large')
    struct.pack_into('<5Q', ram, 0x11f050, length, len(argv), len(env), len(strings), len(name))
    struct.pack_into('<Q', ram, 0x11f090, len(stdin))
    if store_mount is not None:
        target = store_mount.encode()
        if not 0 < len(target) <= 0xf00:
            raise ValueError('invalid store mount length')
        struct.pack_into('<Q', ram, 0x11f0d0, len(target))
        ram[0x11f100:0x11f100+len(target)] = target
    for start, data in [(0x120000, b'' if tail else strings), (0x121000, name), (0x122000, stdin)]:
        ram[start:start+len(data)] = data
    return ram, tail


def archive_capacity(length):
    block = 2 * MIB
    return max(10 * MIB, (length + block - 1) // block * block)


def bundle(image, volume, argv, stdin, environ=ENV, *, store_mount=None):
    ram, tail = boot_header(image, len(volume), argv, stdin, environ, store_mount=store_mount)
    ram.extend(volume)
    ram.extend(tail)
    size = len(volume) + len(tail)
    ram.extend(bytes(archive_capacity(size) - size))
    return ram


def run(runner, path, ram, expected, code, store=None, control='--store', process=False, directory=None, reads=None,
        terminal=None, power=None, expected_missing=(), child_signal=None, file_mib=None):
    if ram is not None:  # Sparse grant tests supply an already populated image.
        path.write_bytes(ram)
    mode = ['--exec'] if store is None else [control, *store]
    env = None if file_mib is None else dict(os.environ, TRAMES_GUEST_FILE_MIB=str(file_mib))
    if terminal is None:
        result = subprocess.run([runner, path, *mode], capture_output=True, text=True, timeout=8, env=env)
        out = result.stdout
    else:
        payload, echo = terminal
        result = subprocess.run([runner, path, *mode], input=payload, capture_output=True, timeout=8, env=env)
        out = result.stderr.decode()
        if result.stdout != echo:
            raise ValueError(f'terminal output {len(result.stdout)} bytes {result.stdout[:80]!r} {out}')
    if result.returncode or 'FAULT 0 0 0\n' not in out:
        raise ValueError(result)
    status, calls, faults, stack, ns = (int(v, 0) for v in re.search(r'^RESULT (.*)$', out, re.M)[1].split())
    output = bytes.fromhex(re.search(r'^OUTPUT (.*)$', out, re.M)[1])
    missing = set(map(int, re.search(r'^ENOSYS(.*)$', out, re.M)[1].split()))
    if child_signal is not None:
        fatal = re.findall(r'^CHILD_FAULT (\d+) (\d+)$', out, re.M)
        if len(fatal) != 1 or int(fatal[0][0]) <= 1 or int(fatal[0][1]) != child_signal:
            raise ValueError(('unexpected child fault', fatal, child_signal))
    if power is not None:
        pid, cad, command = power
        if f'\nPOWER {pid} {cad} {command.hex()}\n' not in out:
            raise ValueError(f'unexpected power report {out}')
    matched = expected.fullmatch(output) if isinstance(expected, re.Pattern) else output == expected
    if (status != code or not matched or not 0 < stack < 65536
            or missing != set(expected_missing)):
        raise ValueError(f'unexpected result {result}')
    if store is not None:
        count, service = map(int, re.search(r'^STORE (.*)$', out, re.M)[1].split())
        if reads is not None:
            records = re.search(r'^BLOCKS(.*)$', out, re.M)[1].split()
            reads.extend(tuple(map(int, entry.split(','))) for entry in records)
        if directory is not None:
            directory.extend(map(int, re.search(r'^DIRECTORY (.*)$', out, re.M)[1].split()))
            if len(directory) != 3 or sum(directory) > count:
                raise ValueError(f'invalid directory counts {result}')
        io = list(map(int, re.search(r'^IO (.*)$', out, re.M)[1].split()))
        if control == '--store' and (io[0] != io[1] or io[0] > count or (count and not io[0])):
            raise ValueError(f'lost or duplicated wake {result}')
        if process:
            return tuple(map(int, re.search(r'^PROCESS (.*)$', out, re.M)[1].split()))
        return calls, faults, stack, ns, count, service, *io
    return calls, faults, stack, ns, sorted(missing)


def sparse_archive(runner, path, image, volume, size):
    # Place both BusyBox and its ELF interpreter at the high end. Each
    # unreferenced extent fits a ustar size field, even at the IPA limit.
    ram = bundle(image, volume, ['/bin/sh', '-c', 'echo high; exit 37'], b'')
    struct.pack_into('<Q', ram, 0x11f050, size)
    with path.open('wb') as out:
        out.write(memoryview(ram)[:RAM])
        space = size - (len(volume) + 511) // 512 * 512
        while space:
            chunk = min(space, 8 << 30)
            header = tarfile.TarInfo('./hole-' + str(space))
            header.size = chunk - 512
            out.write(header.tobuf(tarfile.USTAR_FORMAT))
            out.seek(header.size, 1)
            space -= chunk
        out.write(volume)
        out.truncate(RAM + size)
    run(runner, path, None, b'high\n', 0x4d350025)
    print('archive high end', size, flush=True)


def check_archive_grants(runner, path, image, volume):
    for size in ((4 << 30) + 2 * MIB, MAX_VOLUME):
        sparse_archive(runner, path, image, volume, size)
    # Zero trailing tar blocks let the same executable test each slot.
    for size in (10 * MIB + 1, 192 * MIB + 1):
        if size < len(volume):
            continue
        ram = bundle(image, volume.ljust(size, b'\0'), ['/bin/sh', '-c', 'exit 37'], b'')
        run(runner, path, ram, b'', 0x4d350025)
        struct.pack_into('<Q', ram, 0x11f050, len(ram) - RAM + 1)
        if run(runner, path, ram, b'', 0xe011)[0]:
            raise ValueError('entered userspace past the provider grant')
        print('archive grant', size, len(ram) - RAM, flush=True)
    # A pre-extension template with enough trailing archive bytes to
    # satisfy the new minimum size must still fail before entering EL1.
    old = bundle(image, volume.ljust(12 * MIB, b'\0'), ['/bin/sh'], b'')
    struct.pack_into('<Q', old, 0x11f0d8, 0)
    path.write_bytes(old)
    if subprocess.run([runner, path, '--exec'], capture_output=True, timeout=8).returncode != 2:
        raise ValueError('accepted old archive ABI')
    old = bundle(image, volume.ljust(12 * MIB, b'\0'), ['/bin/sh'], b'')
    struct.pack_into('<Q', old, 0x3000 + (TEXT >> 21) * 8, 0)
    del old[TEXT_IPA:RAM]
    path.write_bytes(old)
    if subprocess.run([runner, path, '--exec'], capture_output=True, timeout=8).returncode != 2:
        raise ValueError('accepted old kernel layout')
    for size in (RAM + 8 * MIB, RAM + 11 * MIB, RAM + MAX_VOLUME + 2 * MIB):
        with path.open('wb') as f:
            f.truncate(size)
        result = subprocess.run([runner, path, '--exec'], capture_output=True, timeout=8)
        if result.returncode != 2 or result.stdout or result.stderr:
            raise ValueError(f'invalid image size {size}: {result}')
    print('rejected 3 provider sizes', flush=True)


def check_boundary(runner, path, image, volume):
    # Only the Guest has this read-only root and these absolute names.
    boundary = ['/bin/sh', '-c', 'cd /etc/../../..; pwd -P; echo changed > /etc/alpine-release; '
            'read version < /etc/alpine-release; echo "$version"']
    expected = b"/\n/bin/sh: can't create /etc/alpine-release: Read-only file system\n3.22.6\n"
    run(runner, path, bundle(image, volume, boundary, b''), expected, 0x4d350000)
    print('root boundary and write rejection passed', flush=True)


def guest(runner, temp, image, binaries, offsets, volume):
    print(image, flush=True)
    path = temp / 'launch.ram'
    for name, argv, stdin, expected, code in CASES:
        ram = bundle(image, volume, argv, stdin)
        report = run(runner, path, ram, expected, 0x4d350000 | code)
        if not report[0] or (name == 'sleep' and report[3] < 10000000):
            raise ValueError(f'bad {name} result: {report}')
        print('guest', name, code, expected, *report, flush=True)
    check_boundary(runner, path, image, volume)
    # Invalid metadata must terminate before the first EL0 call.
    bad = [
        ('oversize', 0x11f050, '<Q', len(ram) - RAM + 1, 0xe011),
        ('bad checksum', RAM, 'B', 0, 0xe01a),
        ('truncated volume', 0x11f050, '<Q', 1030, 0xe01a),
        ('missing executable', 0x121001, 'B', 0, 0xe013),
        ('wrong interpreter', RAM + offsets[0] + binaries[0].index(INTERP.encode()) + 1, 'B', 88, 0xe013),
        ('wrong machine', RAM + offsets[1] + 18, '<H', 62, 0xe012),
        ('missing string', 0x11f058, '<Q', len(argv) + 1, 0xe018),
        ('oversize input', 0x11f090, '<Q', 65537, 0xe019),
    ]
    phoff = struct.unpack_from('<Q', binaries[0], 32)[0]
    count = struct.unpack_from('<H', binaries[0], 56)[0]
    load = next(i for i in range(phoff, phoff + count * 56, 56)
                if struct.unpack_from('<I', binaries[0], i)[0] == 1)
    bad.append(('invalid load flags', RAM + offsets[0] + load + 4, '<I', 8, 0xe016))
    for name, offset, fmt, value, code in bad:
        altered = ram.copy()
        struct.pack_into(fmt, altered, offset, value)
        if run(runner, path, altered, b'', code)[0]:
            raise ValueError(f'entered userspace on {name}')
    # Keep the tar checksum valid so each case reaches its intended check.
    shell = bundle(image, volume, ['/bin/sh', '-c', 'exit 1'], b'')
    headers = [
        ('duplicate', offsets[2], 0, 100, b'./bin/busybox', 0xe01a),
        ('parent traversal', offsets[2], 0, 100, b'./bin/../sh', 0xe01a),
        ('orphan', offsets[2], 0, 100, b'./missing/sh', 0xe01a),
        ('loop', offsets[2], 157, 100, b'/bin/sh', 0xe013),
        ('no execute bit', offsets[0] - 512, 100, 8, b'0000644', 0xe01b),
    ]
    for name, offset, field, width, value, code in headers:
        altered = shell.copy()
        start = RAM + offset
        header = memoryview(altered)[start:start+512]
        header[field:field+width] = value.ljust(width, b'\0')
        header[148:156] = b' ' * 8
        header[148:156] = f'{sum(header):06o}\0 '.encode()
        if run(runner, path, altered, b'', code)[0]:
            raise ValueError(f'entered userspace on {name}')
    print('rejected', len(bad) + len(headers), flush=True)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--grants', action='store_true', help='check large read-only archive bounds')
    parser.add_argument('--native', action='store_true', help='also run the trusted binaries on AArch64 Linux')
    parser.add_argument('runner', type=Path)
    parser.add_argument('rootfs', type=Path)
    parser.add_argument('images', type=Path, nargs='+')
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as directory:
        temp = Path(directory)
        fileset, offsets, volume = files(args.rootfs, temp)
        if args.native:
            native(temp, fileset)
        for template in args.images:
            if args.grants:
                check_archive_grants(args.runner.resolve(), temp / 'limits.ram', template, volume)
            else:
                guest(args.runner.resolve(), temp, template, fileset, offsets, volume)
