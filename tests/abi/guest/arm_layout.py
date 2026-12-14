#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Check linked AArch64 EL1 constants and page permissions before VM launch."""
import argparse
from pathlib import Path
import struct
import tempfile

from arm import (ARENA, BOOT, DATA, INPUT, INPUT_END, PAGE, RODATA, RW, STACK_GUARD,
                 TEXT, TEXT_END, TEXT_IPA, TEXT_TABLE, USER_BASE, UXN, pack)


def verify(kernel):
    elf = kernel.read_bytes()
    ph = struct.unpack_from('<Q', elf, 32)[0]
    stride, count = struct.unpack_from('<HH', elf, 54)
    headers = [ph + i * stride for i in range(count)]
    segments = {i: struct.unpack_from('<IIQQQQQ', elf, i) for i in headers}
    user = kernel.with_name('guest-arm')
    ram = pack(kernel, user)

    def check(offset, expected):
        pte = struct.unpack_from('<Q', ram, offset)[0]
        if pte != expected:
            raise ValueError(f'{offset:#x}: PTE {pte:#x}, expected {expected:#x}')

    check(0x3000 + (TEXT >> 21) * 8, TEXT_TABLE | 3)
    check(0x4000 + TEXT_TABLE // PAGE * 8, TEXT_TABLE | RW | 128)
    for addr in [STACK_GUARD, 0x101000, *range(INPUT_END, USER_BASE, PAGE)]:
        check(0x4000 + addr // PAGE * 8, 0)
    check(0x4000 + INPUT // PAGE * 8, INPUT | RW | 128)
    rx = UXN | 0x783
    gaps = {}
    with tempfile.TemporaryDirectory() as directory:
        bad = Path(directory) / 'bad.elf'
        for label, start, end, flags in [
                ('bootstrap', BOOT, DATA, rx), ('data', DATA, RODATA, RW),
                ('constants', RODATA, STACK_GUARD, RW | 128), ('allocator', ARENA, INPUT, RW),
                ('text', TEXT, TEXT_END, rx)]:
            target, = [i for i, seg in segments.items() if seg[0] == 1 and seg[3] == start]
            _, _, src, _, _, size, _ = segments[target]
            ipa = TEXT_IPA if start == TEXT else start
            if ram[ipa:ipa + size] != elf[src:src + size]:
                raise ValueError(f'{label} differs from linked image')
            table = TEXT_TABLE if start == TEXT else 0x4000 + start // PAGE * 8
            for off in range(0, end - start, PAGE):
                check(table + off // PAGE * 8, (ipa + off) | flags if off < size else 0)
            limit = PAGE if start == BOOT else end - start
            reject_invalid(elf, bad, user, target, start, limit, size, label)
            gaps[label] = limit - size
    print(kernel, 'remaining bytes', gaps)


def reject_invalid(elf, bad, user, header, start, limit, size, label):
    for name, field, fmt, *values in [
            ('missing', 0, 'I', 0), ('writable code', 4, 'I', 7),
            ('permissions', 4, 'I', 6 if label in ('bootstrap', 'constants', 'text') else 5),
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
