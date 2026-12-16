#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Pack the same production Session image for AArch64 HVF and KVM."""
from pathlib import Path
import argparse
import struct
import subprocess
import sys

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent / 'kernel-link'))
from check import inspect_code, inspect_elf, kernel_inputs

RAM = 128 << 20
BASE = 0xffff000000000000
PAGE = 4096
UXN, PXN = 1 << 54, 1 << 53
RW = UXN | PXN | 0x703


def align(n, step=PAGE):
    return (n + step - 1) & -step


def pack(kernel, user):
    # The low root only covers the identity trampoline. All permanent
    # mappings live in TTBR1. The kernel supplies every EL0 translation.
    data = kernel.read_bytes()
    entry, ph = struct.unpack_from('<QQ', data, 24)
    stride, count = struct.unpack_from('<HH', data, 54)
    if entry != 0x10000:
        raise ValueError('unexpected boot PC')
    ram = bytearray(RAM)
    tables = iter(i for i in range(0x3000, 0x100000, PAGE) if i != entry)

    def page(ipa, flags, low=False):
        table = 0x1000 if low else 0x2000
        for shift in (39, 30, 21):
            at = table + ((ipa >> shift) & 511) * 8
            value, = struct.unpack_from('<Q', ram, at)
            if not value:
                value = next(tables) | 3
                struct.pack_into('<Q', ram, at, value)
            table = value & -PAGE
        at = table + ((ipa >> 12) & 511) * 8
        if struct.unpack_from('<Q', ram, at)[0]:
            raise ValueError(f'duplicate boot mapping {ipa:#x}')
        struct.pack_into('<Q', ram, at, ipa | flags)

    end = 0
    for i in range(count):
        kind, flags, off, va, _, size, mem = struct.unpack_from('<IIQQQQQ', data, ph + i * stride)
        if kind != 1:
            continue
        low = va == entry
        start = va if low else va - BASE
        if (start % PAGE or size > mem or off + size > len(data) or start + mem > RAM
                or (low and (mem > PAGE or flags != 5)) or (not low and start < 0x200000)):
            raise ValueError(f'invalid EL1 region {va:#x}')
        for addr in range(start, start + mem, PAGE):
            page(addr, {4: RW | 128, 5: UXN | 0x783, 6: RW}[flags], low)
        ram[start:start + size] = data[off:off + size]
        end = max(end, align(start + mem))

    page(0x100000, RW)
    page(0x101000, RW | 128)
    for addr in range(0x190000, 0x1b0000, PAGE):
        page(addr, RW)
    page(256 << 20, PXN | UXN | 0x407)
    # Non-executable kernel stack with guard pages on both sides.
    top = end + PAGE + (2 << 20)
    image = top + PAGE
    elf = user.read_bytes()
    heap = align(image + len(elf), 65536)
    if heap + (43 << 20) > RAM:
        raise ValueError('static test VM grant too small')
    for addr in range(end + PAGE, top, PAGE):
        page(addr, RW)
    for addr in range(image, image + len(elf), PAGE):
        page(addr, RW | 128)
    for addr in range(heap, RAM, PAGE):
        page(addr, RW)
    ram[image:image + len(elf)] = elf
    struct.pack_into('<6Q', ram, 0x100000, BASE + top, 0, RAM, image, len(elf), heap)
    return memoryview(ram)[:heap]


def build(directory):
    args, _ = kernel_inputs('aarch64-unknown-none-softfloat', [], full=True)
    kernel = directory / 'kernel'
    subprocess.run([*args, '-Cno-redzone=yes', '-Clink-arg=--defsym=trames_boot_cpus=1',
                    '-Clink-arg=-Tguest/aarch64/session/kernel.ld',
                    'guest/aarch64/session/main.rs', '-o', kernel], check=True)
    inspect_elf(kernel, 'aarch64')
    inspect_code(kernel, 'aarch64', guest=True, cpus=1)
    return kernel


def payload(directory):
    tools = Path(subprocess.check_output(['rustc', '--print', 'target-libdir'],
                                         text=True).strip()).parent / 'bin'
    obj = directory / 'arm.o'
    user = directory / 'arm'
    subprocess.run(['clang', '--target=aarch64-linux-gnu', '-DSESSION_BOOT', '-c', HERE / 'arm.S', '-o', obj], check=True)
    subprocess.run([tools / 'rust-lld', '-flavor', 'gnu', '-m', 'aarch64elf', '-z', 'max-page-size=4096',
                    '-T', HERE / 'user.ld', obj, '-o', user], check=True)
    inspect_elf(user, 'aarch64')
    return user


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('output', type=Path)
    out = parser.parse_args().output
    out.mkdir(parents=True, exist_ok=True)
    (out / 'session.ram').write_bytes(pack(build(out), payload(out)))
