#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Fixed ELF layout, private lazy faults and supervisor isolation."""
import argparse
import io
from pathlib import Path
import struct
import subprocess
import tarfile
import tempfile

from arm_layout import RAM, TEXT
from arm_debian import LD, bundle, run, userspace


def misplaced(data, base):
    # Move all PT_LOAD segments and the entry together. The ELF stays
    # well-formed, but EL1 must reject it before entering the interpreter.
    elf = bytearray(data)
    entry, phoff = struct.unpack_from('<QQ', data, 24)
    stride, count = struct.unpack_from('<HH', data, 54)
    delta = base - 0x400000
    struct.pack_into('<Q', elf, 24, entry + delta)
    for pos in range(phoff, phoff + count * stride, stride):
        if struct.unpack_from('<I', data, pos)[0] == 1:
            address = struct.unpack_from('<Q', data, pos + 16)[0]
            struct.pack_into('<Q', elf, pos + 16, address + delta)
    return bytes(elf)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--native', action='store_true')
    parser.add_argument('runner', type=Path)
    parser.add_argument('root', type=Path)
    parser.add_argument('probe', type=Path)
    parser.add_argument('images', type=Path, nargs='+')
    args = parser.parse_args()
    probe = args.probe.read_bytes()
    if probe[16:20] != b'\x02\0\xb7\0':
        raise ValueError('link the AArch64 probe without PIE')
    with tempfile.TemporaryDirectory() as tmp:
        folder = Path(tmp)
        if args.native:
            exe = folder / 'fixed'
            exe.write_bytes(probe)
            exe.chmod(0o700)
            result = subprocess.run([exe, 'faults'], capture_output=True, timeout=8, check=True)
            if result.stdout or result.stderr:
                raise ValueError(result)
            print('native faults', flush=True)
        directory = 'usr/bin/' + 'a' * 94
        files = {'usr/bin/probe': probe, 'usr/bin/low': misplaced(probe, 0x200000),
                 'usr/bin/high': misplaced(probe, 704 << 20), 'usr/bin/text': misplaced(probe, TEXT),
                 directory + '/probe': probe}
        volume = userspace(args.root, (), (LD, 'libc.so.6'), files, directories=[directory])
        # Cross both the former archive limit and the old mount ID stride.
        # Put the executable after the filler entries in sorted order.
        devices = ('dev/null', 'dev/random', 'dev/urandom')
        indexed = {'usr/bin/probe': probe, 'proc/sample': b''}
        def archive():
            return userspace(args.root, (), (LD, 'libc.so.6'), indexed, directories=['proc'])
        with tarfile.open(fileobj=io.BytesIO(archive())) as initial:
            free = 16384 - len(devices) - len(initial.getmembers())
        indexed.update((f'f{i}', b'') for i in range(free))
        full = archive()
        indexed.update((f'g{i}', b'') for i in range(65537 - 16384))
        over = archive()
        for image in args.images:
            print(image, flush=True)
            for name in ('faults', 'guard', 'low', 'high', 'text', 'long'):
                reject = name in ('low', 'high', 'text')
                path = '/' + directory + '/probe' if name == 'long' else '/bin/' + (name if reject else 'probe')
                argv = [path, 'guard' if name == 'long' else name]
                ram = bundle(image, volume, argv, b'')
                report = run(args.runner, folder / 'boot.ram', ram, b'',
                             0xe014 if reject else 0x4d350000)
                if reject and any(report[:2]):
                    raise ValueError(f'entered EL0 for {name}')
                print(name, *report, flush=True)
            # A normalizing parser would accept this as a distinct file
            # under /usr/bin. A traversal must instead fail the mount.
            with tarfile.open(fileobj=io.BytesIO(volume)) as archive:
                start = RAM + archive.getmember('./' + directory + '/probe').offset
            header = memoryview(ram)[start:start + 512]
            if not header[345]:
                raise ValueError('expected split ustar path')
            header[:100] = b'other'.ljust(100, b'\0')
            header[345:500] = b'./usr/bin/../bin'.ljust(155, b'\0')
            header[148:156] = b' ' * 8
            header[148:156] = f'{sum(header):06o}\0 '.encode()
            run(args.runner, folder / 'boot.ram', ram, b'', 0xe01a)
            print('rejected prefix traversal', flush=True)
            for data in (full, over):
                ram = bundle(image, data, ['/bin/probe', 'guard'], b'')
                run(args.runner, folder / 'boot.ram', ram, b'', 0x4d350000)
            print('archive index boundary verified', flush=True)


if __name__ == '__main__':
    main()
