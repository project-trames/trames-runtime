#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Pack a production Session image for HVF, KVM or WHPX."""
from enum import IntEnum
from pathlib import Path
import argparse
import itertools
import os
import struct
import subprocess
import sys
import tarfile

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent / 'kernel-link'))
from check import inspect_code, inspect_elf, kernel_inputs

DEFAULT_RAM = 128 << 20
LOW, GAP = 3 << 30, 1 << 30
AMD64_DIRECT = 0xffff800000000000
BLOCK = 2 << 20
BOARD = 0x54524d534d454d32
MULTI = 0x54524d534d454d33
STRIDE = BLOCK + 4 * 4096
ARM_BASE = 0xffff000000000000
AMD64_BASE = 0xffffffff80000000
# Supervisor aliases of the shared second-level directories. The linked
# x86 image occupies the final two GiB. ARM uses the same upper window.
KERNEL_DIRS = 0xffffffff40000000
PAGE = 4096
UXN, PXN = 1 << 54, 1 << 53
RW = UXN | PXN | 0x703


def align(n, step=PAGE):
    return (n + step - 1) & -step


def sized(data):
    return struct.pack('<Q', len(data)) + data


def filesystem(rootfs, memory=None):
    """Decode tar records without extracting paths on the build machine."""
    image = bytearray()
    with tarfile.open(rootfs) as archive:
        for entry in archive:
            if entry.issparse():
                raise ValueError("sparse rootfs input")
            if entry.isdir():
                kind = 0
            elif entry.isfile():
                kind = 1
            elif entry.issym():
                kind = 2
            elif entry.islnk():
                kind = 3
            elif entry.isdev():
                kind = 4
            else:
                raise ValueError(f"unsupported tar member {entry.name!r}")
            image += sized(entry.name.encode('utf-8', 'surrogateescape'))
            image += struct.pack('<QQQqQ', entry.mode, entry.uid, entry.gid, int(entry.mtime), kind)
            if kind == 1:
                if memory is not None and entry.size > memory - len(image):
                    raise ValueError('rootfs exceeds launch RAM')
                image += sized(archive.extractfile(entry).read())
            elif kind in (2, 3):
                image += sized(entry.linkname.encode('utf-8', 'surrogateescape'))
            elif kind == 4:
                major, minor = entry.devmajor, entry.devminor
                if not (0 <= major <= 0xfff and 0 <= minor <= 0xfffff):
                    raise ValueError('invalid Linux device number')
                mode = 0o10000 if entry.isfifo() else 0o20000 if entry.ischr() else 0o60000
                dev = 0 if entry.isfifo() else (major << 8) | (minor & 255) | ((minor & ~255) << 12)
                image += struct.pack('<QQ', mode, dev)
            if memory is not None and len(image) > memory:
                raise ValueError('rootfs exceeds launch RAM')
    return bytes(image)


class Init(IntEnum):
    DISABLED = 0
    CONTAINER = 1
    MACHINE = 2


def launch(root, argv, environment, stdin, *, systemd=Init.DISABLED, reopen=False):
    def strings(items):
        return struct.pack('<Q', len(items)) + b''.join(sized(item.encode()) for item in items)
    if reopen and root:
        raise ValueError('a persistent disk reopen has no archive')
    header = b'TRAMESD' if reopen else b'TRAMESR'
    header += b'2' + struct.pack('<Q', Init(systemd)) if systemd else b'1'
    return header + strings(argv) + strings(environment) + sized(stdin) + root


def pack(kernel, user, memory=None, *, max_memory=None):
    # No allocation proportional to unused RAM. The output contains just
    # boot tables, kernel, stack, and private launch input. The monitor supplies
    # zero-filled, initially untouched backing for the rest of the grant.
    data = kernel.read_bytes()
    entry, ph = struct.unpack_from('<QQ', data, 24)
    stride, count = struct.unpack_from('<HH', data, 54)
    machine, = struct.unpack_from('<H', data, 18)
    if entry != 0x10000 or machine not in (62, 183):
        raise ValueError('unexpected boot PC or ELF architecture')
    x86 = machine == 62
    base = AMD64_BASE if x86 else ARM_BASE
    direct = AMD64_DIRECT if x86 else ARM_BASE
    rw = (1 << 63) | 3 if x86 else RW
    ro = rw & ~2 if x86 else RW | 128
    rx = 1 if x86 else UXN | 0x783
    segments = []
    end = 0
    for i in range(count):
        kind, flags, off, va, _, size, mem = struct.unpack_from('<IIQQQQQ', data, ph + i * stride)
        if kind != 1:
            continue
        low = va == entry
        start = va if low else va - base
        if (start % PAGE or size > mem or off + size > len(data) or va + mem > 1 << 64
                or (low and (mem > PAGE or flags != 5)) or (not low and start < BLOCK)):
            raise ValueError(f'invalid kernel region {va:#x}')
        segments.append((start, off, size, mem, flags, low))
        end = max(end, align(start + mem))

    boot, = [off for _, off, _, _, _, low in segments if low]
    cpus, = struct.unpack_from('<Q', data, boot + PAGE - 8)
    if cpus < 1:
        raise ValueError('unsupported CPU topology')
    top = end + PAGE + BLOCK
    image = top + PAGE if cpus == 1 else end + cpus * STRIDE
    payload = user if isinstance(user, bytes) else user.read_bytes()
    prefix = align(image + len(payload))
    if memory is None:
        memory = align(max(DEFAULT_RAM, prefix + len(payload) * 2 + BLOCK), BLOCK)
    # AArch64 TCR_EL1.IPS is 36 bits. On amd64 the last PML4 slot
    # contains the separately linked kernel, outside the direct map.
    limit = ((1 << 47) - (1 << 39)) if x86 else (1 << 36) - GAP
    if memory % PAGE or not 0 < memory <= limit:
        raise ValueError('invalid RAM grant for the board address space')
    capacity = memory if max_memory is None else max_memory
    if not memory <= capacity <= limit or (capacity > memory and (capacity | memory) % BLOCK):
        raise ValueError('hot-add requires aligned boot and maximum grants within the direct map')
    # Reserve an upper bound for table pages. The dense direct map needs
    # a directory per GiB and one parent per 512 GiB. Each contiguous
    # interval needs at most two leaf tables for its unaligned ends.
    # The low trampoline, the control/device area and the linked amd64
    # kernel also need separate paths (at most three tables each).
    scratch = [i for i in range(0x3000, 0x100000, PAGE) if i != entry]
    directories = sum((capacity + (1 << shift) - 1) >> shift for shift in (30, 39))
    intervals = len(segments) + 3 * cpus + 4  # stacks, entropy, reports, GIC and data
    # Leave room for holes and delayed VA reuse. Never reduce the direct
    # grant. Even on the largest amd64 board the last slot is available.
    first = max((direct + capacity + (1 << 39) - 1) >> 39,
                (KERNEL_DIRS - 4 * capacity) >> 39)
    if not x86:
        first = max(first, (direct + (1 << 47)) >> 39)  # above the GIC
    roots = (1 << 25) - first
    extra = max(0, directories + roots + 2 + 2 * intervals + 3 * 3 - len(scratch))
    heap = prefix + extra * PAGE
    if heap + 2 * PAGE > memory:
        raise ValueError('RAM grant cannot hold the boot image and heap metadata')
    ram = bytearray(heap)
    tables = itertools.chain(scratch, range(prefix, heap, PAGE))

    def physical(offset):
        return offset if offset < LOW else offset + GAP

    def mapping(va, pa, flags, block=False, low=False):
        table = 0x1000 if low or x86 else 0x2000
        for shift in ((39, 30) if block else (39, 30, 21)):
            at = table + ((va >> shift) & 511) * 8
            value, = struct.unpack_from('<Q', ram, at)
            if not value:
                value = physical(next(tables)) | 3
                struct.pack_into('<Q', ram, at, value)
            elif (value & 0x83) != 3:
                raise ValueError(f'conflicting boot table {va:#x}')
            pa_table = value & -PAGE
            table = pa_table if pa_table < LOW else pa_table - GAP
        at = table + ((va >> (21 if block else 12)) & 511) * 8
        if struct.unpack_from('<Q', ram, at)[0]:
            raise ValueError(f'duplicate boot mapping {va:#x}')
        if block:
            flags = flags | 128 if x86 else flags & ~2
        struct.pack_into('<Q', ram, at, pa | flags)

    def interval(start, stop, flags, window=direct):
        while start < stop:
            block = start % BLOCK == 0 and start + BLOCK <= stop
            mapping(window + start, physical(start), flags, block)
            start += BLOCK if block else PAGE

    for start, off, size, mem, flags, low in segments:
        if low:
            mapping(start, start, rx, low=True)
        else:
            interval(start, start + mem, {4: ro, 5: rx, 6: rw}[flags], base)
        ram[start:start + size] = data[off:off + size]
    mapping(direct + 0x100000, 0x100000, rw)
    if cpus == 1:
        mapping(direct + 0x101000, 0x101000, rw)  # supervisor-only per-CPU RNG key
    if x86:
        mapping(direct + 0x2000, 0x2000, ro)
        mapping(direct + 0x110000, 0xfee00000, rw | 0x18)
    else:
        redist = 0x120000 if cpus == 1 else 1 << 46
        # GICD control and the SPI routing registers occupy separate pages.
        for offset, ipa in [(0x110000, 0xc8000000), (0x116000, 0xc8006000),
                            (0x140000, 0xd0000000)]:
            mapping(direct + offset, ipa, PXN | UXN | 0x407)
        for i in range(2 * cpus):
            mapping(direct + redist + i * 0x10000, 0xca000000 + i * 0x10000, PXN | UXN | 0x407)
    for cpu in range(cpus):
        sp = top + cpu * STRIDE
        interval(sp - BLOCK, sp, rw)
        if cpus > 1:
            interval(sp + PAGE, sp + 2 * PAGE, rw)
            interval(sp + 2 * PAGE, sp + 3 * PAGE, rw)
    # Supervisor NX. The arena pins the input until the last reader
    # retires. Never donate the extra table pages in [prefix, heap).
    interval(image, prefix, rw)
    # Stage one describes the aperture. No additional RAM is accessible
    # until the monitor actually maps an extension in the second stage.
    interval(heap, capacity, rw)
    # User CR3 roots inherit the same supervisor branches. Give the guest
    # access to these directories alone, never a writable alias of CR3.
    root = 0x1000 if x86 else 0x2000
    for index in range(roots):
        slot = root + ((first + index) & 511) * 8
        entry, = struct.unpack_from('<Q', ram, slot)
        if not entry:
            entry = physical(next(tables)) | 3
            struct.pack_into('<Q', ram, slot, entry)
        mapping(KERNEL_DIRS + index * PAGE, entry & -PAGE, rw)
    if x86:
        # The shared initial root retains the trampoline for late CPUs.
        # All other CR3s copy only its upper half, with no low alias.
        ram[0x2800:0x3000] = ram[0x1800:0x2000]
    ram[image:image + len(payload)] = payload
    struct.pack_into('<7Q', ram, 0x100000, direct + top, 0, memory, image, len(payload), heap,
                     BOARD if cpus == 1 else MULTI)
    struct.pack_into('<3Q', ram, 0x100000 + 16 * 8, cpus, STRIDE, 1)
    if capacity > memory:
        struct.pack_into('<Q', ram, 0x100000 + 51 * 8, capacity)
    struct.pack_into('<Q', ram, 0x100000 + 96 * 8, first << 39)
    return memoryview(ram)


def product(kernel, memory, *, max_memory=None):
    """Product ABI: active CPU prefix, grant-sized RAM and directory exports."""
    image = pack(kernel, b'', memory, max_memory=max_memory)
    struct.pack_into('<Q', image, 0x100000 + 58 * 8, 0x54524d5350524432)
    return image


def build(directory, amd64=False, cpus=1, *, scatter_probe=False, write_probe=False,
          register_probe=False, display_probe=False, exit_probe=False, exit_bench=False,
          handoff_probe=False, file_probe=False, boot_probe=None):
    if cpus < 1:
        raise ValueError("Session requires an online CPU")
    arch = "amd64" if amd64 else "aarch64"
    isa = "x86_64" if amd64 else "aarch64"
    features = 'guest-amd64,guest-crng' if amd64 else 'guest-crng'
    if handoff_probe:
        features += ',trames-session/handoff-probe'
    args, _ = kernel_inputs('x86_64-unknown-none' if amd64 else 'aarch64-unknown-none-softfloat',
                            ['--features', features], full=True)
    if boot_probe is not None:
        if boot_probe not in ('arena', 'guard', 'pause') or cpus != (1 if boot_probe == 'guard' else 2):
            raise ValueError('invalid boot diagnostic or CPU count')
        args.extend(['--cfg', 'arena_probe' if boot_probe == 'arena' else 'session_' + boot_probe + '_probe'])
    if handoff_probe:
        args.extend(['--cfg', 'session_handoff_probe'])
    if file_probe:
        args.extend(['--cfg', 'session_file_probe'])
    if scatter_probe:
        args.extend(['--cfg', 'session_scatter_probe'])
    if write_probe:
        args.extend(['--cfg', 'session_write_probe'])
    if display_probe:
        args.extend(['--cfg', 'session_display_probe'])
    if register_probe:
        args.extend(['--cfg', 'session_register_probe'])
    if exit_probe:
        args.extend(['--cfg', 'session_exit_probe'])
    if exit_bench:
        args.extend(['--cfg', 'session_exit_bench'])
    kernel = directory / 'kernel'
    base = AMD64_BASE if amd64 else ARM_BASE
    subprocess.run([*args, '-Cno-redzone=yes', f'-Clink-arg=--defsym=trames_boot_cpus={cpus}',
                    f'-Clink-arg=--defsym=trames_text={base + 0x200000:#x}',
                    '-Clink-arg=-Tguest/common/session.ld',
                    f'guest/{arch}/session/main.rs', '-o', kernel], check=True,
                   env=dict(os.environ, TRAMES_BOOT_CPUS=str(cpus)))
    inspect_elf(kernel, isa)
    inspect_code(kernel, isa, guest=True, cpus=cpus)
    return kernel


def payload(directory, amd64=False, *, probe=False, threads=False, workload=None, avx=False):
    tools = Path(subprocess.check_output(['rustc', '--print', 'target-libdir'],
                                         text=True).strip()).parent / 'bin'
    name = ('amd64_session' if probe else 'init') if amd64 else 'arm'
    if threads:
        name = 'amd64_threads' if amd64 else 'arm_threads'
    if workload is not None:
        name = workload
    isa = 'x86_64' if amd64 else 'aarch64'
    obj = directory / (name + '.o')
    user = directory / name
    subprocess.run(['clang', f'--target={isa}-linux-gnu', '-DSESSION_BOOT', f'-DUSER_AVX={int(avx)}', '-c', HERE / (name + '.S'), '-o', obj], check=True)
    subprocess.run([tools / 'rust-lld', '-flavor', 'gnu', '-m', 'elf_x86_64' if amd64 else 'aarch64elf', '-z', 'max-page-size=4096',
                    '-T', HERE / 'user.ld', obj, '-o', user], check=True)
    inspect_elf(user, isa)
    return user


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('output', type=Path)
    parser.add_argument('--amd64', action='store_true')
    parser.add_argument('--cpus', type=int, default=1)
    parser.add_argument('--memory-mib', type=int, help='RAM grant, defaults to fit the launch image')
    parser.add_argument('--max-memory-mib', type=int, help='optional physical expansion limit in MiB')
    parser.add_argument('--product', action='store_true',
                        help='build an empty template; CPUs and MiB are capacities, not required launch sizes')
    parser.add_argument('--display-probe', action='store_true',
                        help='run Linux SCM_RIGHTS and short transfers against the display fixture')
    parser.add_argument('--rootfs', type=Path)
    parser.add_argument('--env', action='append', default=[])
    parser.add_argument('--stdin', type=Path)
    parser.add_argument('--argv', nargs=argparse.REMAINDER)
    args = parser.parse_args()
    if bool(args.rootfs) != bool(args.argv):
        parser.error('--rootfs and --argv must be provided together')
    out = args.output
    out.mkdir(parents=True, exist_ok=True)
    memory = None if args.memory_mib is None else args.memory_mib << 20
    maximum = None if args.max_memory_mib is None else args.max_memory_mib << 20
    if args.display_probe:
        if args.product or args.rootfs or args.env or args.stdin:
            parser.error('--display-probe is a standalone test image')
        from session_probes import build_probes
        probe, = build_probes(out.resolve(), args.amd64, ['session_display'])
        kernel = build(out, args.amd64, args.cpus, display_probe=True)
        (out / 'session.ram').write_bytes(pack(kernel, probe.read_bytes(), memory, max_memory=maximum))
        sys.exit(0)
    if args.product:
        if not memory or args.rootfs or args.env or args.stdin:
            parser.error('--product requires --memory-mib and no launch arguments')
        image = product(build(out, args.amd64, args.cpus), memory, max_memory=maximum)
        (out / f'session-{args.cpus}-{args.memory_mib}.ram').write_bytes(image)
        sys.exit(0)
    user = (launch(filesystem(args.rootfs, memory), args.argv, args.env,
                   args.stdin.read_bytes() if args.stdin else b'')
            if args.rootfs else payload(out, args.amd64))
    (out / 'session.ram').write_bytes(pack(build(out, args.amd64, args.cpus), user, memory, max_memory=maximum))
