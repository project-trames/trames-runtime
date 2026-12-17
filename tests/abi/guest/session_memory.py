#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Run the same RAM grant, frame and allocator checks on all Session boards."""
import argparse
from pathlib import Path
import struct
import subprocess
import tempfile

from arm_session import (AMD64_BASE, AMD64_DIRECT, ARM_BASE, BLOCK, GAP, KERNEL_DIRS, LOW,
                         PAGE, filesystem, launch, pack, sized)
from arm_session_check import check


def cases(rootfs, selected=None):
    root = filesystem(rootfs)
    env = ['PATH=/bin:/usr/bin']
    for name, mib in [('small', 48), ('odd', 173), ('high', 3136)]:
        if selected and name not in selected:
            continue
        # Hardware frames come from the high end of a free run. With
        # 3136 MiB this puts CR3/TTBR0 and ordinary leaves above 4 GiB.
        cmd = ('set -e; test "$(ulimit -v)" = unlimited; '
               'read label total unit < /proc/meminfo; test "$label" = MemTotal:; '
               f'test "$total" -gt {mib * 1024 // 4}; test "$total" -lt {mib * 1024}; '
               'cat /etc/alpine-release')
        yield name, mib << 20, launch(root, ['/bin/sh', '-c', cmd], env, b''), b'3.22.6\n'

    # Cross the old 8 MiB single allocation and 40 MiB partition limits.
    if not selected or 'large' in selected:
        stream = bytes(range(256)) * (48 << 12)
        yield 'large', 512 << 20, launch(root, ['/bin/cat'], env, stream), stream
        del stream

    if selected and 'archive' not in selected:
        return

    # Larger than the former board, boot with automatic sizing. Verify
    # that the imported file is writable and both ends remain intact.
    content = b'begin' + bytes(129 << 20) + b'end'
    record = sized(b'large') + struct.pack('<QQQqQ', 0o644, 0, 0, 0, 1) + sized(content)
    del content
    # Exercise inode growth on the very same root, with no synthetic quota.
    directories = b''.join(sized(f'd{i}'.encode()) + struct.pack('<QQQqQ', 0o755, 0, 0, 0, 0)
                           for i in range(1100))
    cmd = 'set -e; test -d /d1099; head -c 5 /large; echo ok >> /large; tail -c 6 /large'
    image = launch(root + record + directories, ['/bin/sh', '-c', cmd], env, b'')
    del record
    yield 'archive', None, image, b'beginendok\n'


def layout(kernel):
    # Walk the image without allocating a guest-sized host buffer. The amd64
    # case also crosses a PML4 boundary and exhausts low table scratch space.
    with kernel.open('rb') as elf:
        elf.seek(18)
        x86 = elf.read(2) == b'\x3e\x00'
    direct = AMD64_DIRECT if x86 else ARM_BASE
    size = ((513 if x86 else 63) << 30) - PAGE
    image = pack(kernel, b'input', size)
    stack, _, _, start, _, heap = struct.unpack_from('<6Q', image, 0x100000)

    def lookup(va):
        table = 0x2000
        for shift in (39, 30, 21, 12):
            at = table + ((va >> shift) & 511) * 8
            value, = struct.unpack_from('<Q', image, at)
            if not value & 1:
                return None
            assert not value & (4 if x86 else 64)  # supervisor only
            address = value & 0x000ffffffffff000
            if shift == 12 or (shift == 21 and (value & 128 if x86 else not value & 2)):
                if va == direct + start or KERNEL_DIRS <= va < KERNEL_DIRS + BLOCK:
                    assert value & (1 << 63 if x86 else 1 << 53)  # NX
                    assert (value & 2 if x86 else not value & 128)  # writable by kernel
                return address + (va & ((1 << shift) - 1))
            table = address if address < LOW else address - GAP

    assert heap == len(image) < LOW
    first, = struct.unpack_from('<Q', image, 0x100000 + 96 * 8)
    assert first % (1 << 39) == 0 and direct + size <= first < KERNEL_DIRS
    assert KERNEL_DIRS - first >= 4 * size
    for i, va in enumerate(range(first, KERNEL_DIRS, 1 << 39)):
        parent, = struct.unpack_from('<Q', image, 0x2000 + ((va >> 39) & 511) * 8)
        assert parent & 0xfff == 3 and lookup(va) is None
        assert lookup(KERNEL_DIRS + i * PAGE) == parent & -PAGE
    assert lookup(KERNEL_DIRS - PAGE) is None
    assert struct.unpack_from("<Q", image, 0x100000 + 18 * 8)[0] == 1
    cpus, stride = struct.unpack_from('<2Q', image, 0x100000 + 128)
    assert cpus >= 1
    for cpu in range(cpus):
        sp = stack + cpu * stride
        assert lookup(sp) is None and lookup(sp - BLOCK - PAGE) is None
        for va in (sp - BLOCK, sp - PAGE):
            assert lookup(va) == va - direct
        if cpus > 1:
            assert lookup(sp + PAGE) == sp + PAGE - direct
            assert lookup(sp + 2 * PAGE) == sp + 2 * PAGE - direct
        if cpus > 1 and not x86:
            for part in range(2):
                offset = (cpu * 2 + part) * 0x10000
                assert lookup(direct + (1 << 46) + offset) == 0xca000000 + offset
    assert lookup((AMD64_BASE if x86 else ARM_BASE) + BLOCK) == BLOCK
    if x86:
        assert image[0x2000:0x2800] == bytes(2048)
        assert image[0x1800:0x2000] == image[0x2800:0x3000]
        assert lookup(direct + 0x2000) == 0x2000
        assert lookup(direct + 0x110000) == 0xfee00000
        assert lookup(direct + BLOCK) is None
    else:
        assert lookup(direct + 0x110000) == 0xc8000000
        assert lookup(direct + 0x116100) == 0xc8006100
        assert lookup(direct + 0x140100) == 0xd0000100
    for offset in (start, heap, LOW - PAGE, LOW, LOW + PAGE, size - PAGE):
        assert lookup(direct + offset) == offset + (GAP if offset >= LOW else 0)
    assert lookup(direct + size) is None


def rejected(kernel, monitor, ram):
    layout(kernel)
    for size in (0, 1 << 20, (48 << 20) + 1, 1 << 48):
        try:
            pack(kernel, b'', size)
        except ValueError:
            continue
        raise AssertionError(f'accepted invalid grant {size}')
    image = pack(kernel, b'input', 48 << 20)
    # Corrupt the marker, grant alignment, input extent or heap boundary.
    # The monitor must reject each image before starting a CPU.
    corrupt = [(6, 0), (2, (48 << 20) + 1), (4, 2**64 - 1), (5, 4096), (18, 2), (3, 0x200001)]
    # A packed launch image is never a grant of a physical NIC.
    corrupt.append((19, 0x54524d534e455431))
    if struct.unpack_from('<Q', image, 0x100000 + 128)[0] > 1:
        corrupt += [(0, 0), (6, 0x54524d534d454d32), (16, 1), (16, 2**64 - 1), (17, 0)]
    for index, value in corrupt:
        field = 0x100000 + 8 * index
        original = bytes(image[field:field+8])
        struct.pack_into('<Q', image, field, value)
        ram.write_bytes(image)
        image[field:field+8] = original
        reject(monitor, ram)
    ram.write_bytes(image[:-1])
    reject(monitor, ram)
    ram.write_bytes(image)
    with ram.open('ab') as out:
        out.write(b'x')
    reject(monitor, ram)


def reject(monitor, ram):
    run = subprocess.run([monitor, ram, '--capture'], capture_output=True, timeout=5)
    if run.returncode != 2 or run.stdout:
        raise AssertionError((run.returncode, run.stdout[:256], run.stderr[:256]))


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('rootfs', type=Path)
    parser.add_argument('--kernel', type=Path, required=True)
    parser.add_argument('--monitor', type=Path, required=True)
    parser.add_argument('--case', action='append', choices=['invalid', 'small', 'odd', 'high', 'large', 'archive'])
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as directory:
        ram = Path(directory) / 'session.ram'
        if not args.case or 'invalid' in args.case:
            rejected(args.kernel, args.monitor.resolve(), ram)
            print('invalid grants and malformed prefixes rejected', flush=True)
        for name, grant, image, expected in cases(args.rootfs, args.case):
            ram.write_bytes(pack(args.kernel, image, grant))
            print(name, check(args.monitor.resolve(), ram, (expected, b'', 0)), flush=True)
            del image, expected
