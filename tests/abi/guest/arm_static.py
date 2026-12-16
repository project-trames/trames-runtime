#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Standalone AArch64 executable layouts, entry stack and replacement."""
import argparse
from pathlib import Path
import struct
import subprocess
import tempfile

from arm_debian import LD, userspace, bundle, run


def segmented(fixed):
    # 20 disjoint PT_LOAD mappings. The entry on the last page returns
    # the first byte of the penultimate, proving both were installed.
    count = 20
    base = 0x400000
    data = bytearray(count * 4096)
    data[:64] = fixed[:64]
    struct.pack_into('<QQQ', data, 24, base + len(data) - 4096, 64, 0)
    struct.pack_into('<HHHH', data, 56, count, 0, 0, 0)
    for i in range(count):
        offset = i * 4096
        struct.pack_into('<II6Q', data, 64 + i * 56, 1, 5 if i == count-1 else 4,
                         offset, base + offset, 0, 4096, 4096, 4096)
    data[-8192] = 27
    # adrp x0, .-4096 / ldrb w0, [x0] / mov x8, #93 / svc #0
    struct.pack_into('<4I', data, len(data)-4096, 0xf0ffffe0, 0x39400000, 0xd2800ba8, 0xd4000001)
    return data


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--native', action='store_true')
    parser.add_argument('runner', type=Path)
    parser.add_argument('root', type=Path)
    parser.add_argument('fixed', type=Path)
    parser.add_argument('pie', type=Path)
    parser.add_argument('images', nargs='*', type=Path)
    args = parser.parse_args()
    fixed, pie = args.fixed.read_bytes(), args.pie.read_bytes()
    for code, kind in [(fixed, 2), (pie, 3)]:
        if struct.unpack_from('<HH', code, 16) != (kind, 183):
            parser.error('expected AArch64 ET_EXEC and ET_DYN in order')
    many = segmented(fixed)
    # Extend the earlier mapping over page 18, then replace that page
    # with a different file offset. The entry must see the later mapping.
    overlap = bytearray(many)
    overlap[-12288] = 45
    struct.pack_into('<QQ', overlap, 64+17*56+32, 8192, 8192)
    struct.pack_into('<Q', overlap, 64+18*56+8, 17*4096)
    permissions = bytearray(many)
    for index, flags in [(1, 0), (18, 2), (19, 1)]:
        struct.pack_into('<I', permissions, 64+index*56+4, flags)
    rwx = bytearray(many)
    struct.pack_into('<I', rwx, 64+19*56+4, 7)
    valid = [('fixed', fixed, 0), ('pie', pie, 0), ('many', many, 27),
             ('overlap', overlap, 45), ('permissions', permissions, 27), ('rwx', rwx, 27)]
    bad = bytearray(many)
    struct.pack_into('<H', bad, 18, 62)  # wrong machine
    if args.native:
        with tempfile.TemporaryDirectory() as tmp:
            for name, data, status in valid:
                exe = Path(tmp) / name
                exe.write_bytes(data)
                exe.chmod(0o700)
                result = subprocess.run([exe, 'ok'], capture_output=True, timeout=5)
                if result.returncode != status or result.stdout or result.stderr:
                    raise ValueError(result)
                print('native', name)
    elif not args.images:
        parser.error('provide at least one image or --native')
    files = {'usr/bin/' + name: data for name, data, _ in valid}
    files['usr/bin/bad'] = bad
    archive = userspace(args.root, ['dash'], [LD, 'libc.so.6'], files)
    cases = [(name, ['/bin/' + name, 'ok'], status) for name, _, status in valid] + [
        ('replace', ['/bin/pie', 'dynamic'], 0),
        ('rollback', ['/bin/fixed', 'reject'], 0),
        ('machine', ['/bin/bad'], None),
        ('watch', ['/bin/fixed', 'watch'], 0),
        ('write', ['/bin/fixed', 'copy'], 0),
        # Launch programs come from the immutable boot archive. The
        # provider attaches before first entry to userspace.
        ('cold', ['/bin/dash', '-ec', 'exec /tmp/copied ok'], 0),
    ]
    for image in args.images:
        with tempfile.TemporaryDirectory() as tmp:
            folder = Path(tmp)
            print(image, flush=True)
            for name, argv, status in cases:
                print('running', name, flush=True)
                ram = bundle(image, archive, argv, b'')
                expected = 0xe012 if status is None else 0x4d350000 | status
                report = run(args.runner, folder / 'boot.ram', ram, b'', expected,
                             (folder / 'disk', str(2 << 20)), '--store')
                if status is None and any(report[:2]):
                    raise ValueError('entered rejected executable')
                if name == 'cold' and report[4] == 0:
                    raise ValueError('no provider reads on cold exec')
                print(name, *report, flush=True)


if __name__ == '__main__':
    main()
