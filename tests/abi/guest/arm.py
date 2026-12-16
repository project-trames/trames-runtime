#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Build an identical AArch64 boot image for HVF and KVM."""
import argparse
from pathlib import Path
import struct
import subprocess
import sys

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent / 'kernel-link'))
from check import inspect_code, inspect_elf, kernel_inputs

PAGE = 4096
STACK_GUARD = 0xef000
# Boot allocator metadata after the second downward-growing stack.
ARENA, INPUT = 0x112000, 0x11f000
BOOT, DATA, RODATA = 0x10000, 0x20000, 0xd0000
INPUT_END, USER_BASE = 0x170000, 0x180000
# VA above the dynamic ELF range. IPA immediately after the static loan pool.
TEXT, TEXT_TABLE = 260 << 20, 0xc000
TEXT_IPA, RAM = 4 << 20, 6 << 20
TEXT_END = TEXT + RAM - TEXT_IPA
# Private EL1 zero segment between the resident arena and EL0 sigreturn.
BSS, BSS_END = 0x1b0000, 0x1d0000
PXN = 1 << 53
UXN = 1 << 54
RW = PXN | UXN | 0x703


def pack(kernel, user):
    ram = bytearray(RAM)

    def put(offset, value):
        struct.pack_into('<Q', ram, offset, value)

    def pages(start, end, flags):
        for addr in range(start, end, PAGE):
            offset = 0x4000 + addr // PAGE * 8
            if addr >= 0x200000 or struct.unpack_from('<Q', ram, offset)[0]:
                raise ValueError(f'overlapping page {addr:#x}')
            put(offset, addr | flags)

    put(0x3000 + (TEXT >> 21) * 8, TEXT_TABLE | 3)
    put(0x1000, 0x2003)
    put(0x2000, 0x3003)
    put(0x3000, 0x4003)
    put(0x3008, 0x7003)
    # EL1 installs the fixed block or elastic leaf table at 0x3010.
    # EL1 device VAs start at 512 MiB. The low IPAs stay unchanged.
    put(0x3800, 0x600000 | PXN | UXN | 0x405)  # terminal device
    # GICv3 distributor and redistributors, EL1 Device-nGnRE.
    for addr in (0x8000000, 0xa000000):
        put(0x3800 + (addr >> 21) * 8, addr | PXN | UXN | 0x405)
    pages(0x1000, 0x5000, RW)
    pages(0x6000, 0x8000, RW)
    pages(0xa000, 0xc000, RW)
    pages(TEXT_TABLE, TEXT_TABLE + PAGE, RW | 128)
    for stack in (STACK_GUARD + PAGE, 0x102000):
        pages(stack, stack + 65536, RW)
        ram[stack:stack + 65536] = b'\xa5' * 65536
    pages(INPUT, INPUT_END, RW | 128)
    pages(USER_BASE, 0x190000, RW)
    ram[USER_BASE:0x190000] = b'\xcc' * 65536
    # Resident boot arena payload in guest/common/arena.rs. EL1 RW, XN.
    pages(0x190000, BSS, RW)
    pages(0x1e0000, 0x1f0000, RW | 64)
    data = user.read_bytes()
    if len(data) > 0x50000:
        raise ValueError('user file exceeds boot window')
    put(INPUT, len(data))
    put(INPUT + 0xd8, 0x41524348)  # high archive ABI, replaced by provider IPA
    ram[0x120000:0x120000 + len(data)] = data
    data = kernel.read_bytes()
    entry, ph = struct.unpack_from('<QQ', data, 24)
    stride, count = struct.unpack_from('<HH', data, 54)
    if entry != BOOT:
        raise ValueError('unexpected boot address')
    # One PT_LOAD per region. Keep holes and both stack guards unmapped.
    regions = {
        BOOT: (BOOT + PAGE, 5), DATA: (RODATA, 6), RODATA: (STACK_GUARD, 4),
        ARENA: (INPUT, 6), BSS: (BSS_END, 6), TEXT: (TEXT_END, 5),
    }
    for i in range(count):
        kind, flags, off, va, _, size, mem = struct.unpack_from('<IIQQQQQ', data, ph + i * stride)
        if kind != 1:
            continue
        region = regions.pop(va, None)
        if (not region or not mem or va + mem > region[0] or flags != region[1]
                or size != (0 if va == BSS else mem) or off + size > len(data)):
            raise ValueError(f'unexpected EL1 segment {va:#x}')
        if va == TEXT:
            for offset in range(0, mem, PAGE):
                put(TEXT_TABLE + offset // PAGE * 8, (TEXT_IPA + offset) | UXN | 0x783)
            ram[TEXT_IPA:TEXT_IPA + size] = data[off:off + size]
        else:
            pages(va, va + mem, {4: RW | 128, 5: UXN | 0x783, 6: RW}[flags])
            ram[va:va + size] = data[off:off + size]
    if regions:
        raise ValueError(f'missing EL1 segments {sorted(regions)}')
    return ram


def build(simd, negative, clobber, pause, ring_probe=False, arena_probe=False):
    target = 'aarch64-unknown-none' if simd else 'aarch64-unknown-none-softfloat'
    # Bound EL1 code growth from inlining without borrowing either vCPU stack.
    args, directory = kernel_inputs(target, ['--features', 'guest-entropy'], rebuild_core=simd, opt_level=2)
    if simd:
        args.extend(['--cfg', 'kernel_simd'])
    if pause:
        args.extend(['--cfg', 'pause_probe'])
        directory = directory / 'pause'
        directory.mkdir(exist_ok=True)
    if clobber:
        args.extend(['--cfg', 'clobber_q'])
        directory = directory / 'clobber'
        directory.mkdir(exist_ok=True)
    if negative:
        args.extend(['--cfg', 'lose_q31'])
        directory = directory / 'negative'
        directory.mkdir(exist_ok=True)
    if ring_probe:
        args.extend(['--cfg', 'ring_probe'])
        directory = directory / 'ring-probe'
        directory.mkdir(exist_ok=True)
    src = Path('guest/aarch64')
    if arena_probe:
        args.extend(['--cfg', 'arena_probe'])
        directory = directory / 'arena'
        directory.mkdir(exist_ok=True)
    kernel = directory / 'guest-kernel'
    subprocess.run([*args, '-Cno-redzone=yes', f'-Clink-arg=--defsym=arm_stack_guard={STACK_GUARD}',
                    f'-Clink-arg=--defsym=arm_arena={ARENA}', f'-Clink-arg=--defsym=arm_input={INPUT}',
                    f'-Clink-arg=--defsym=arm_rodata={RODATA}',
                    f'-Clink-arg=--defsym=arm_data={DATA}',
                    f'-Clink-arg=--defsym=arm_text={TEXT}',
                    f'-Clink-arg=--defsym=arm_text_end={TEXT_END}',
                    f'-Clink-arg=--defsym=arm_bss={BSS}', f'-Clink-arg=--defsym=arm_bss_end={BSS_END}',
                    '-Clink-arg=-Tguest/aarch64/kernel.ld',
                    src / 'main.rs', '-o', kernel], check=True)
    inspect_elf(kernel, 'aarch64')
    inspect_code(kernel, 'aarch64', guest=True, simd=simd)
    tools = Path(subprocess.check_output(['rustc', '--print', 'target-libdir'],
                                         text=True).strip()).parent / 'bin'
    for source, name in [('arm', 'arm'), ('arm_threads', 'threads')]:
        user = directory / f'guest-{source}'
        obj = user.with_suffix('.o')
        subprocess.run(['clang', '--target=aarch64-linux-gnu', '-c', HERE / f'{source}.S', '-o', obj], check=True)
        subprocess.run([tools / 'rust-lld', '-flavor', 'gnu', '-m', 'aarch64elf', '-z', 'max-page-size=4096',
                        '-T', HERE / 'user.ld', obj, '-o', user], check=True)
        inspect_elf(user, 'aarch64')
        image = directory / f'{name}.ram'
        image.write_bytes(pack(kernel, user))
        print(image)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--arena-probe', action='store_true', help='test two-CPU resident allocation')
    parser.add_argument('--simd', action='store_true')
    parser.add_argument('--pause', action='store_true', help='test-only stop during zero-page promotion')
    parser.add_argument('--negative', action='store_true', help='drop the upper half of Q31 on return')
    parser.add_argument('--ring-probe', action='store_true', help='pass ring file fixtures to dynamic EL0')
    parser.add_argument('--clobber', action='store_true', help='clear all vectors inside the exception handler')
    args = parser.parse_args()
    if args.negative and not args.simd:
        parser.error('--negative requires --simd')
    if args.clobber and (not args.simd or args.negative):
        parser.error('--clobber requires --simd without --negative')
    if args.pause and (args.negative or args.clobber):
        parser.error('--pause is a separate control image')
    if args.ring_probe and (args.pause or args.negative):
        parser.error('--ring-probe requires a normal dynamic image')
    build(args.simd, args.negative, args.clobber, args.pause, args.ring_probe, args.arena_probe)
