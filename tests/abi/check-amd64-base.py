#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Compile-only Linux UAPI/assembler oracle plus host-side ELF/stack loading.
No guest instruction is executed. Requires clang, Rust's rust-lld, and Cargo.
"""
import argparse
import json
from pathlib import Path
import struct
import subprocess

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument('--out', type=Path, required=True)
parser.add_argument('--uapi', type=Path, help='NDK kernel UAPI include root (optional on Linux)')
parser.add_argument('--skip-uapi', action='store_true', help='reuse unchanged UAPI checks; validate the changed ELF/code only')
args = parser.parse_args()
root = Path(__file__).resolve().parents[2]
out = args.out.resolve()
out.mkdir(parents=True, exist_ok=True)


def run(*command):
    subprocess.run([str(x) for x in command], cwd=root, check=True)


def integer(data, at, size=8):
    return int.from_bytes(data[at:at + size], 'little')


def cstring(data, at):
    return data[at:data.index(0, at)].decode()


includes = []
if args.uapi:
    includes = ['-isystem', args.uapi / 'x86_64-linux-android', '-isystem', args.uapi]
for name in ([] if args.skip_uapi else ['x86_64-signal', 'x86_64-syscall', 'x86_64-memory']):
    run('clang', '--target=x86_64-linux-gnu', '-ffreestanding', *includes,
        '-std=c11', '-Werror', '-c', root / f'tests/abi/{name}.c', '-o', out / f'{name}.o')
run('clang', '--target=x86_64-linux-gnu', '-c', root / 'tests/abi/amd64-entry.S', '-o', out / 'entry.o')
run('python3', root / 'crates/trames-linux/src/vdso/rebuild.py', '--arch', 'x86_64', '--check', '--elf', out / 'vdso-native.elf')
sysroot = subprocess.check_output(['rustc', '--print', 'sysroot'], text=True).strip()
host = next(line[6:] for line in subprocess.check_output(['rustc', '-vV'], text=True).splitlines() if line.startswith('host: '))
lld = Path(sysroot) / f'lib/rustlib/{host}/bin/rust-lld'
for kind, flags in [('exec', ['-static']), ('pie', ['-pie', '--no-dynamic-linker'])]:
    run(lld, '-flavor', 'gnu', '-m', 'elf_x86_64', *flags, '-e', '_start', '-o', out / f'{kind}.elf', out / 'entry.o')
    run('cargo', 'run', '--locked', '--offline', '-p', 'trames-linux', '--example', 'amd64-base-oracle', '--',
        out / f'{kind}.elf', out / 'vdso.elf', out / 'arm-vdso.elf')

obj = (out / 'vdso-native.elf').read_bytes()
shoff, shsize, shnum, stridx = integer(obj, 40), integer(obj, 58, 2), integer(obj, 60, 2), integer(obj, 62, 2)
sections = [struct.unpack_from('<IIQQQQIIQQ', obj, shoff + i * shsize) for i in range(shnum)]
strtab = sections[stridx]
names = obj[strtab[4]:strtab[4] + strtab[5]]
text_section = next(s for s in sections if cstring(names, s[0]) == '.text')
assembled = obj[text_section[4]:text_section[4] + text_section[5]]
vdso = (out / 'vdso.elf').read_bytes()
assert integer(vdso, 18, 2) == 62
phoff, phsize, phnum = integer(vdso, 32), integer(vdso, 54, 2), integer(vdso, 56, 2)
headers = [struct.unpack_from('<IIQQQQQQ', vdso, phoff + i * phsize) for i in range(phnum)]


def file_offset(address):
    for p in headers:
        if p[0] == 1 and p[3] <= address < p[3] + p[5]:
            return p[2] + address - p[3]
    raise AssertionError(f'not in PT_LOAD: {address:#x}')


dynamic = next(p for p in headers if p[0] == 2)
tags = {}
for at in range(dynamic[2], dynamic[2] + dynamic[5], 16):
    tag, value = struct.unpack_from('<QQ', vdso, at)
    if tag == 0:
        break
    tags[tag] = value
count = integer(vdso, file_offset(tags[4]) + 4, 4)
assert count == 13
strings = file_offset(tags[5])
symbols = {}
for i in range(1, count):
    at = file_offset(tags[6]) + i * tags[11]
    name, info, other, section, address, size = struct.unpack_from('<IBBHQQ', vdso, at)
    name = cstring(vdso, strings + name)
    assert info == 0x12 and section != 0 and size > 0
    assert integer(vdso, file_offset(tags[0x6ffffff0]) + i * 2, 2) == 2
    code = vdso[file_offset(address):file_offset(address) + size]
    offset = address - text_section[3]
    assert code == assembled[offset:offset + size], name
    symbols[name] = {'address': address, 'size': size, 'bytes': code.hex()}
standard = {'clock_gettime', 'clock_getres', 'gettimeofday', 'time', 'getcpu', 'getrandom'}
assert set(symbols) == standard | {'__vdso_' + name for name in standard}
for name in standard:
    assert symbols[name] == symbols['__vdso_' + name]
verdef = file_offset(tags[0x6ffffffc])
assert integer(vdso, verdef + 4, 2) == 2
aux = verdef + integer(vdso, verdef + 12, 4)
version = cstring(vdso, strings + integer(vdso, aux, 4))
assert version == 'LINUX_2.6'
report = {'uapi': 'not rerun' if args.skip_uapi else 'passed', 'ELF_EXEC_and_DYN_loading': 'passed', 'vdso_freestanding_code_bytes': 'passed',
          'version': version, 'symbols': symbols, 'guest_execution': False}
(out / 'oracle.json').write_text(json.dumps(report, indent=2) + '\n')
print(json.dumps(report, indent=2))
