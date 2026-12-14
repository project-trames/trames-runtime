#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Check linked AArch64 EL1 constants and page permissions before VM launch."""
import argparse
from pathlib import Path
import struct
import tempfile

from arm import ARENA, INPUT, RW, PAGE, RODATA, STACK_GUARD, USER_BASE, pack


def verify(kernel):
    elf = kernel.read_bytes()
    ph = struct.unpack_from('<Q', elf, 32)[0]
    stride, count = struct.unpack_from('<HH', elf, 54)
    headers = [ph + i * stride for i in range(count)]
    segments = {i: struct.unpack_from('<IIQQQQQ', elf, i) for i in headers}
    header, = [i for i, seg in segments.items() if seg[0] == 1 and seg[3] == RODATA]
    _, _, offset, _, _, size, _ = segments[header]
    heap, = [i for i, seg in segments.items() if seg[0] == 1 and seg[3] == ARENA]
    _, _, src, _, _, length, _ = segments[heap]
    user = kernel.with_name('guest-arm')
    ram = pack(kernel, user)
    if ram[ARENA:ARENA + length] != elf[src:src + length]:
        raise ValueError('allocator differs from linked image')
    for addr in range(ARENA, INPUT + PAGE, PAGE):
        pte = struct.unpack_from('<Q', ram, 0x4000 + addr // PAGE * 8)[0]
        expected = addr | RW | 128 if addr == INPUT else addr | RW if addr < ARENA + length else 0
        if pte != expected:
            raise ValueError(f'{addr:#x}: allocator PTE {pte:#x}, expected {expected:#x}')
    if ram[RODATA:RODATA + size] != elf[offset:offset + size]:
        raise ValueError('constants differ from linked image')
    for addr in [STACK_GUARD, 0x101000, *range(RODATA, USER_BASE, PAGE)]:
        pte = struct.unpack_from('<Q', ram, 0x4000 + addr // PAGE * 8)[0]
        # EL1 read-only, PXN + UXN. Leave guards and unused tail unmapped.
        expected = addr | (3 << 53) | 0x783 if RODATA <= addr < RODATA + size else 0
        if pte != expected:
            raise ValueError(f'{addr:#x}: PTE {pte:#x}, expected {expected:#x}')

    limit = USER_BASE - RODATA
    with tempfile.TemporaryDirectory() as directory:
        bad = Path(directory) / 'bad.elf'
        for target, start, capacity, length, label, wrong in [
                (header, RODATA, limit, size, 'constants', 6),
                (heap, ARENA, INPUT - ARENA, length, 'allocator', 4)]:
            reject_invalid(elf, bad, user, target, start, capacity, length, label, wrong)
    end = max(va + mem for kind, _, _, va, _, _, mem in segments.values() if kind == 1 and va < STACK_GUARD)
    print(kernel, 'guard gap', STACK_GUARD - end, 'constants gap', limit - size)


def reject_invalid(elf, bad, user, header, start, limit, size, label, wrong):
    for name, field, fmt, *values in [
            ('missing', 0, 'I', 0), ('permissions', 4, 'I', wrong), ('executable', 4, 'I', 5),
            ('truncated', 8, 'Q', len(elf)), ('underflow', 16, 'Q', start - PAGE),
            ('zero fill', 40, 'Q', size + 1), ('overflow', 32, 'QQ', limit + 1, limit + 1)]:
        data = bytearray(elf)
        struct.pack_into('<' + fmt, data, header + field, *values)
        bad.write_bytes(data)
        try:
            pack(bad, user)
        except ValueError:
            continue
        raise ValueError(f'accepted {name} {label} segment')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('kernel', nargs='+', type=Path)
    for path in parser.parse_args().kernel:
        verify(path)
