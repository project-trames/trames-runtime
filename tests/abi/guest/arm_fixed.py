#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Fixed ELF layout, private lazy faults and supervisor isolation."""
import argparse
from pathlib import Path
import struct
import subprocess
import tempfile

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
        files = {'usr/bin/probe': probe, 'usr/bin/low': misplaced(probe, 0x200000),
                 'usr/bin/high': misplaced(probe, 272 << 20)}
        volume = userspace(args.root, (), (LD, 'libc.so.6'), files)
        for image in args.images:
            print(image, flush=True)
            for name in ('faults', 'guard', 'low', 'high'):
                reject = name in ('low', 'high')
                argv = ['/bin/' + (name if reject else 'probe'), name]
                ram = bundle(image, volume, argv, b'')
                report = run(args.runner, folder / 'boot.ram', ram, b'',
                             0xe014 if reject else 0x4d350000)
                if reject and any(report[:2]):
                    raise ValueError(f'entered EL0 for {name}')
                print(name, *report, flush=True)


if __name__ == '__main__':
    main()
