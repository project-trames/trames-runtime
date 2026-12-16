#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Build trusted amd64 fixture ELFs and one identical RAM image for VM transports."""
import argparse
import json
from pathlib import Path
import struct
import subprocess
import sys

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent / 'kernel-link'))
from check import inspect_code, inspect_elf, kernel_inputs

PAGE = 4096
NX = 1 << 63


def pack(kernel, user, *, program=False, avx=False, memory=False, smp=False):
    ram = bytearray(4 << 20)

    def put(addr, value):
        struct.pack_into('<Q', ram, addr, value)

    for base in (0x1000, 0x2000, 0x3000):
        put(base, (base + PAGE) | 7)

    def map_pages(start, end, flags):
        for addr in range(start, end, PAGE):
            offset = 0x4000 + addr // PAGE * 8
            if struct.unpack_from('<Q', ram, offset)[0]:
                raise ValueError(f'overlapping page at {addr:#x}')
            put(offset, addr | flags | 1)

    map_pages(0x1000, 0x5000, NX | 2)
    put(0x4000 + 5 * 8, 0xfee00000 | NX | 0x1b)  # supervisor UC local APIC
    ram[0xf0000:0x100000] = bytes([0xa5]) * 0x10000
    map_pages(0x102000, 0x112000, NX | 2)  # IST1 interrupt stack
    map_pages(0x114000, 0x118000, NX | 2)  # IST2 emergency stack
    map_pages(0xf0000, 0x100000, NX | 2)
    if smp:
        put(0x11f048, 256)  # two processors, initial cross-CPU round trips
        for start, end in [(0xc0000, 0xd0000), (0xd2000, 0xe2000), (0xe4000, 0xe8000)]:
            ram[start:end] = bytes([0xa5]) * (end - start)
            map_pages(start, end, NX | 2)
    map_pages(0x190000, 0x191000, NX | 6)  # probe timing records
    map_pages(0x1c0000, 0x1d0000, NX | 6)
    map_pages(0x1e0000, 0x1f0000, NX | 6)
    # Guest initializes the next leaf table. 0x8000 remains a zero frame.
    map_pages(0x7000, 0x8000, NX | 2)
    if memory:
        map_pages(0x9000, 0xa000, NX | 2)
        put(0x11f020, 1)
    data = user.read_bytes()
    if len(data) > 0x50000:
        raise ValueError('user ELF exceeds the boot file window')
    put(0x11f000, len(data))
    put(0x11f008, int(program))
    put(0x11f010, int(avx))
    map_pages(0x6000, 0x7000, NX | 2)
    map_pages(0xa000, 0xb000, NX | 2)  # boot heap counters
    ram[0x120000:0x120000 + len(data)] = data
    map_pages(0x11f000, 0x170000, NX)
    # Poison the private backing. Guest must clear BSS and publish user PTEs.
    ram[0x180000:0x190000] = bytes([0xcc]) * 0x10000
    map_pages(0x180000, 0x190000, NX | 2)
    elf, start, end = kernel, 0x10000, 0xbf000
    inspect_elf(elf, 'x86_64')
    data = elf.read_bytes()
    entry, ph = struct.unpack_from('<QQ', data, 24)
    stride, count = struct.unpack_from('<HH', data, 54)
    if entry != start:
        raise ValueError(f'unexpected entry {entry:#x}')
    for i in range(count):
        kind, flags, off, va, _, size, mem = struct.unpack_from(
            '<IIQQQQQ', data, ph + i * stride)
        if kind != 1 or not mem:
            continue
        if not (start <= va < va + mem <= end and size <= mem and
                off + size <= len(data) and flags in (4, 5, 6)):
            raise ValueError(f'unexpected segment {va:#x} size {mem:#x}')
        map_pages(va & -PAGE, va + mem, (flags & 2) | (0 if flags & 1 else NX))
        ram[va:va + size] = data[off:off + size]
    return ram


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--arena-probe', action='store_true', help='test two-CPU resident allocation')
    parser.add_argument('--smp', action='store_true', help='boot a second vCPU for guest IPIs')
    parser.add_argument('--pause', action='store_true', help='test-only exit with a held futex bucket')
    parser.add_argument('--simd', action='store_true', help='enable SSE2 and save state on entry')
    parser.add_argument('--negative', action='store_true', help='damage XMM14 or the upper half of YMM14 (requires --simd)')
    parser.add_argument('--overflow', action='store_true', help='fault on the main stack guard')
    programs = parser.add_mutually_exclusive_group()
    programs.add_argument('--sleep', action='store_true', help='run timed waits and idle wakeups')
    programs.add_argument('--pressure', action='store_true', help='exercise four independently reclaimable memory ranges')
    programs.add_argument('--elastic', action='store_true', help='grow and return the final 64 anonymous frames')
    programs.add_argument('--deferred', action='store_true', help='interrupt a migrated syscall with no rescue tick')
    programs.add_argument('--deadlines', action='store_true', help='race wake against expiry on both CPUs')
    programs.add_argument('--handoff', action='store_true', help='exercise cross-CPU futex handoff')
    programs.add_argument('--shared', action='store_true', help='race anonymous page fills and revoke live translations')
    programs.add_argument('--parallel', action='store_true', help='exercise dual CPU clone and migration')
    programs.add_argument('--preempt', action='store_true', help='run competing CPU-bound threads')
    programs.add_argument('--threads', action='store_true', help='exercise task reuse and batch wake')
    programs.add_argument('--memory', action='store_true', help='build the page and futex workload')
    programs.add_argument('--program', type=Path, help='trusted static ELF in the boot window')
    parser.add_argument('--avx', action='store_true', help='preserve user YMM upper halves via XSAVE')
    programs.add_argument('--init', action='store_true', help='build the standalone Linux init example')
    options = parser.parse_args()
    elastic = options.elastic or options.pressure
    if elastic and not options.smp:
        parser.error('elastic memory requires --smp')
    if options.deferred and not options.smp:
        parser.error('--deferred requires --smp')
    if options.pause and not (options.handoff and options.smp):
        parser.error('--pause requires --smp --handoff')
    if options.arena_probe and not options.smp:
        parser.error('--arena-probe requires --smp')
    if options.smp and (options.overflow or options.negative):
        parser.error('failure probes require one processor')
    if options.overflow and options.negative:
        parser.error('choose one failure probe')
    simd = options.simd
    if options.negative and not simd:
        parser.error('--negative requires --simd')
    target = 'x86_64-unknown-none'
    if simd:
        # Keep the kernel code model, no red zone, same linker and panic policy.
        spec = json.loads(subprocess.check_output([
            'rustc', '--print', 'target-spec-json', '-Zunstable-options', '--target', target]))
        del spec['rustc-abi'], spec['metadata']
        spec['features'] = '+sse,+sse2,-avx,-avx2'
        target = Path('target/guest-sse.json')
        target.parent.mkdir(exist_ok=True)
        target.write_text(json.dumps(spec))
    args, directory = kernel_inputs(target, ['--features', 'guest-amd64'], rebuild_core=simd)
    if simd:
        args.extend(['--cfg', 'kernel_simd'])
    if options.memory:
        args.extend(['--cfg', 'memory_probe'])
    if options.avx:
        args.extend(['--cfg', 'user_avx'])
        directory = directory / 'avx'
        directory.mkdir(exist_ok=True)
    if options.overflow:
        args.extend(['--cfg', 'overflow_probe'])
        directory = directory / 'overflow'
        directory.mkdir(exist_ok=True)
    if options.negative:
        args.extend(['--cfg', 'lose_xmm14'])
        directory = directory / 'negative'
        directory.mkdir(exist_ok=True)
    if options.smp:
        directory = directory / 'smp'
        directory.mkdir(exist_ok=True)
    if options.arena_probe:
        args.extend(['--cfg', 'arena_probe'])
        directory = directory / 'arena'
        directory.mkdir(exist_ok=True)
    if elastic:
        args.extend(['--cfg', 'elastic'])
        directory = directory / 'elastic'
        directory.mkdir(exist_ok=True)
    if options.pause:
        args.extend(['--cfg', 'pause_probe'])
        directory = directory / 'pause'
        directory.mkdir(exist_ok=True)
    if options.deferred:
        args.extend(['--cfg', 'deferred_probe'])
        directory = directory / 'deferred'
        directory.mkdir(exist_ok=True)
    kernel = directory / 'guest-kernel'
    src = Path('guest/amd64')
    subprocess.run([*args, '-Cno-redzone=yes', '-Clink-arg=-Tguest/common/kernel.ld',
                    src / 'main.rs', '-o', kernel], check=True)
    inspect_code(kernel, 'x86_64', guest=True, simd=simd, avx=options.avx)
    tools = Path(subprocess.check_output(['rustc', '--print', 'target-libdir'],
                                         text=True).strip()).parent / 'bin'
    workload = next((item for item in ('memory', 'threads', 'preempt', 'sleep', 'parallel', 'shared', 'handoff', 'deadlines', 'deferred', 'elastic', 'pressure') if getattr(options, item)), None)
    if options.program:
        user = options.program
    else:
        name = workload or ('init' if options.init else 'user')
        user = directory / f'guest-{name}'
        obj = user.with_suffix('.o')
        source = HERE / f'{name}.S'
        subprocess.run(['clang', '--target=x86_64-linux-gnu', '-c',
                        f'-DUSER_AVX={int(options.avx)}', source, '-o', obj], check=True)
        subprocess.run([tools / 'rust-lld', '-flavor', 'gnu', '-m', 'elf_x86_64',
                        '-T', HERE / 'user.ld', obj, '-o', user], check=True)
    program = bool(options.program or options.init or workload)
    image = directory / ('program.ram' if program else 'guest.ram')
    if workload:
        image = directory / f'{workload}.ram'
    image.write_bytes(pack(kernel, user, program=program, avx=options.avx, memory=options.memory, smp=options.smp))
    if elastic:
        with image.open('r+b') as f:
            f.seek(0x11f068)
            f.write(struct.pack('<QQ', 1, 4 if options.pressure else 1))
            f.seek(0x4000 + 11 * 8)
            f.write(struct.pack('<Q', 0xb000 | NX | 3))  # supervisor direct-map table
    if options.pause:
        with image.open('r+b') as f:
            f.seek(0x11f060)
            f.write(struct.pack('<Q', 1))  # default to pausing CPU 0
    if options.deferred:
        with image.open('r+b') as f:
            f.seek(0x11f030)
            f.write(struct.pack('<Q', 1))  # no automatic timeslice
    print(image)


if __name__ == '__main__':
    main()
