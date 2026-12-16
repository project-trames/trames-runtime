#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Pack a production Session image for HVF, KVM or WHPX."""
from pathlib import Path
import argparse
import struct
import subprocess
import sys
import tarfile

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent / 'kernel-link'))
from check import inspect_code, inspect_elf, kernel_inputs

RAM = 128 << 20
ARM_BASE = 0xffff000000000000
AMD64_BASE = 0xffffffff80000000
PAGE = 4096
UXN, PXN = 1 << 54, 1 << 53
RW = UXN | PXN | 0x703


def align(n, step=PAGE):
    return (n + step - 1) & -step


def sized(data):
    return struct.pack('<Q', len(data)) + data


def filesystem(rootfs):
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
                if entry.size > RAM - len(image):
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
            if len(image) > RAM:
                raise ValueError('rootfs exceeds launch RAM')
    return bytes(image)


def launch(root, argv, environment, stdin):
    def strings(items):
        return struct.pack('<Q', len(items)) + b''.join(sized(item.encode()) for item in items)
    return b'TRAMESR1' + strings(argv) + strings(environment) + sized(stdin) + root


def pack(kernel, user):
    # Only the bootstrap trampoline uses an identity mapping.
    # Session supplies every user translation on both architectures.
    data = kernel.read_bytes()
    entry, ph = struct.unpack_from('<QQ', data, 24)
    stride, count = struct.unpack_from('<HH', data, 54)
    if entry != 0x10000:
        raise ValueError('unexpected boot PC')
    machine, = struct.unpack_from('<H', data, 18)
    if machine not in (62, 183):
        raise ValueError('unexpected ELF architecture')
    x86 = machine == 62
    base = AMD64_BASE if x86 else ARM_BASE
    rw = (1 << 63) | 3 if x86 else RW
    ro = rw & ~2 if x86 else RW | 128
    rx = 1 if x86 else UXN | 0x783
    ram = bytearray(RAM)
    tables = iter(i for i in range(0x3000, 0x100000, PAGE) if i != entry)

    def page(ipa, flags, low=False, physical=None):
        table = 0x1000 if low or x86 else 0x2000
        va = ipa if low else base + ipa
        for shift in (39, 30, 21):
            at = table + ((va >> shift) & 511) * 8
            value, = struct.unpack_from('<Q', ram, at)
            if not value:
                value = next(tables) | 3
                struct.pack_into('<Q', ram, at, value)
            table = value & -PAGE
        at = table + ((va >> 12) & 511) * 8
        if struct.unpack_from('<Q', ram, at)[0]:
            raise ValueError(f'duplicate boot mapping {ipa:#x}')
        struct.pack_into('<Q', ram, at, (ipa if physical is None else physical) | flags)

    end = 0
    for i in range(count):
        kind, flags, off, va, _, size, mem = struct.unpack_from('<IIQQQQQ', data, ph + i * stride)
        if kind != 1:
            continue
        low = va == entry
        start = va if low else va - base
        if (start % PAGE or size > mem or off + size > len(data) or start + mem > RAM
                or (low and (mem > PAGE or flags != 5)) or (not low and start < 0x200000)):
            raise ValueError(f'invalid kernel region {va:#x}')
        for addr in range(start, start + mem, PAGE):
            page(addr, {4: ro, 5: rx, 6: rw}[flags], low)
        ram[start:start + size] = data[off:off + size]
        end = max(end, align(start + mem))

    page(0x100000, rw)
    page(0x101000, ro)
    if x86:
        page(0x1000, rw)
        page(0x110000, rw | 0x18, physical=0xfee00000)
    else:
        for addr in range(0x190000, 0x1b0000, PAGE):
            page(addr, rw)
        for ipa in (128 << 20, 160 << 20, (160 << 20) + 65536, 256 << 20):
            page(ipa, PXN | UXN | 0x407)
    # Non-executable kernel stack with guard pages on both sides.
    top = end + PAGE + (2 << 20)
    image = top + PAGE
    payload_bytes = user if isinstance(user, bytes) else user.read_bytes()
    heap = align(image + len(payload_bytes), 65536)
    if heap + (43 << 20) > RAM:
        raise ValueError('static test VM grant too small')
    for addr in range(end + PAGE, top, PAGE):
        page(addr, rw)
    for addr in range(image, image + len(payload_bytes), PAGE):
        page(addr, ro)
    for addr in range(heap, RAM, PAGE):
        page(addr, rw)
    ram[image:image + len(payload_bytes)] = payload_bytes
    struct.pack_into('<6Q', ram, 0x100000, base + top, 0, RAM, image, len(payload_bytes), heap)
    return memoryview(ram)[:heap]


def build(directory, amd64=False):
    arch = "amd64" if amd64 else "aarch64"
    isa = "x86_64" if amd64 else "aarch64"
    args, _ = kernel_inputs('x86_64-unknown-none' if amd64 else 'aarch64-unknown-none-softfloat',
                            ['--features', 'guest-amd64,guest-entropy' if amd64 else 'guest-entropy'], full=True)
    kernel = directory / 'kernel'
    base = AMD64_BASE if amd64 else ARM_BASE
    subprocess.run([*args, '-Cno-redzone=yes', '-Clink-arg=--defsym=trames_boot_cpus=1',
                    f'-Clink-arg=--defsym=trames_text={base + 0x200000:#x}',
                    '-Clink-arg=-Tguest/common/session.ld',
                    f'guest/{arch}/session/main.rs', '-o', kernel], check=True)
    inspect_elf(kernel, isa)
    inspect_code(kernel, isa, guest=True, cpus=1)
    return kernel


def payload(directory, amd64=False, *, probe=False):
    tools = Path(subprocess.check_output(['rustc', '--print', 'target-libdir'],
                                         text=True).strip()).parent / 'bin'
    name = ('amd64_session' if probe else 'init') if amd64 else 'arm'
    isa = 'x86_64' if amd64 else 'aarch64'
    obj = directory / (name + '.o')
    user = directory / name
    subprocess.run(['clang', f'--target={isa}-linux-gnu', '-DSESSION_BOOT', '-c', HERE / (name + '.S'), '-o', obj], check=True)
    subprocess.run([tools / 'rust-lld', '-flavor', 'gnu', '-m', 'elf_x86_64' if amd64 else 'aarch64elf', '-z', 'max-page-size=4096',
                    '-T', HERE / 'user.ld', obj, '-o', user], check=True)
    inspect_elf(user, isa)
    return user


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('output', type=Path)
    parser.add_argument('--amd64', action='store_true')
    parser.add_argument('--rootfs', type=Path)
    parser.add_argument('--env', action='append', default=[])
    parser.add_argument('--stdin', type=Path)
    parser.add_argument('--argv', nargs=argparse.REMAINDER)
    args = parser.parse_args()
    if bool(args.rootfs) != bool(args.argv):
        parser.error('--rootfs and --argv must be provided together')
    out = args.output
    out.mkdir(parents=True, exist_ok=True)
    user = (launch(filesystem(args.rootfs), args.argv, args.env,
                   args.stdin.read_bytes() if args.stdin else b'')
            if args.rootfs else payload(out, args.amd64))
    (out / 'session.ram').write_bytes(pack(build(out, args.amd64), user))
