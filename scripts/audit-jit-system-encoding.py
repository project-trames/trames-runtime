#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Assemble the complete admitted fixed-state system list with existing LLVM 23.

This is a profile list, not a claim that every architecturally allocated system
register is safe to forward. HINT uses the complete architectural immediate.
"""
import argparse
import ctypes
import hashlib
import json
from pathlib import Path
import struct
import subprocess
import tempfile

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument('--write', action='store_true')
args = parser.parse_args()
root = Path(__file__).resolve().parents[1]
dest = root / 'docs/validation/jit-system-encoding-20261128'
rows = []
for name in ['tpidr_el0', 'tpidrro_el0', 'tpidr2_el0', 'ctr_el0', 'dczid_el0',
             'cntfrq_el0', 'cntpct_el0', 'cntvct_el0', 'cntpctss_el0', 'cntvctss_el0',
             'nzcv', 'fpcr', 'fpsr', 'rndr', 'rndrrs']:
    for reg in range(32):
        operand = 'xzr' if reg == 31 else f'x{reg}'
        rows.append(('read', name, reg, f'mrs {operand}, {name}'))
for name in ['tpidr_el0', 'tpidr2_el0', 'nzcv', 'fpcr', 'fpsr']:
    for reg in range(32):
        operand = 'xzr' if reg == 31 else f'x{reg}'
        rows.append(('write', name, reg, f'msr {name}, {operand}'))
for name in ['zva', 'cvau', 'cvac', 'civac', 'ivau']:
    for reg in range(32):
        operand = 'xzr' if reg == 31 else f'x{reg}'
        rows.append(('cache', name, reg, f'{"ic" if name == "ivau" else "dc"} {name}, {operand}'))
for name in ['dmb', 'dsb', 'isb', 'clrex']:
    for option in range(16):
        rows.append(('barrier' if name != 'clrex' else 'clrex', name, option, f'{name} #{option}'))
rows.extend([('barrier', 'sb', 0, 'sb')])
for immediate in range(128):
    rows.append(('hint', 'hint', immediate, f'hint #{immediate}'))
for name in ['wfet', 'wfit']:
    for reg in range(32):
        rows.append(('hint', name, reg, f'{name} {"xzr" if reg == 31 else f"x{reg}"}'))
for name in ['cfinv', 'xaflag', 'axflag']:
    rows.append(('flags', name, 0, name))
assembly = '.text\n' + '\n'.join(row[-1] for row in rows) + '\n'
with tempfile.TemporaryDirectory(prefix='trames-system-llvm-') as directory:
    directory = Path(directory)
    source = directory / 'fixture.rs'
    obj = directory / 'fixture.o'
    source.write_text('#![no_std]\ncore::arch::global_asm!(r###"' + assembly + '"###,options(raw));\n')
    subprocess.run(['rustc', '--edition=2021', '--crate-type=lib', '--emit=obj', '-Ctarget-feature=+v9.4a,+sme,+rand,+flagm,+altnzcv,+wfxt', str(source), '-o', str(obj)], check=True)
    data = obj.read_bytes()
assert data[:6] == b'\x7fELF\x02\x01'
offset = struct.unpack_from('<Q', data, 40)[0]
size, count, names_index = struct.unpack_from('<HHH', data, 58)
sections = [struct.unpack_from('<IIQQQQIIQQ', data, offset + i * size) for i in range(count)]
names_section = sections[names_index]
names = data[names_section[4]:names_section[4] + names_section[5]]
text = [data[s[4]:s[4] + s[5]] for s in sections if names[s[0]:].split(b'\0', 1)[0] == b'.text']
assert len(text) == 1 and len(text[0]) == len(rows) * 4
words = struct.unpack('<' + 'I' * len(rows), text[0])
assert len(set(words)) == len(words) == 1060
assert all(word >> 24 == 0xd5 for word in words)
sysroot = Path(subprocess.check_output(['rustc', '--print', 'sysroot'], text=True).strip())
library = next((sysroot / 'lib').glob('libLLVM.so.23*'))
llvm = ctypes.CDLL(str(library))
for name in ['LLVMInitializeAArch64TargetInfo', 'LLVMInitializeAArch64TargetMC', 'LLVMInitializeAArch64Disassembler']:
    getattr(llvm, name)()
llvm.LLVMCreateDisasmCPUFeatures.restype = ctypes.c_void_p
llvm.LLVMCreateDisasmCPUFeatures.argtypes = [ctypes.c_char_p, ctypes.c_char_p, ctypes.c_char_p, ctypes.c_void_p, ctypes.c_int, ctypes.c_void_p, ctypes.c_void_p]
llvm.LLVMDisasmInstruction.restype = ctypes.c_size_t
llvm.LLVMDisasmInstruction.argtypes = [ctypes.c_void_p, ctypes.c_void_p, ctypes.c_uint64, ctypes.c_uint64, ctypes.c_void_p, ctypes.c_size_t]
context = llvm.LLVMCreateDisasmCPUFeatures(b'aarch64-linux-gnu', b'generic', b'+v9.4a,+sme,+rand,+wfxt', None, 0, None, None)
for word in words:
    data = ctypes.create_string_buffer(word.to_bytes(4, 'little'))
    output = ctypes.create_string_buffer(256)
    assert llvm.LLVMDisasmInstruction(context, data, 4, 0, output, 256) == 4, hex(word)
files = {
    'category.S': assembly,
    'category.words': ''.join(f'{w:08x} {kind} {name} {reg}\n' for w, (kind, name, reg, _) in zip(words, rows)),
    'oracle.json': json.dumps({'profile_encodings': len(words), 'complete_byte_scope': 1 << 24, 'hints': 128,
                              'rustc': subprocess.check_output(['rustc', '-Vv'], text=True),
                              'llvm_library_sha256': hashlib.sha256(library.read_bytes()).hexdigest()}, indent=2) + '\n',
}
if args.write:
    dest.mkdir(parents=True, exist_ok=True)
for name, content in files.items():
    if args.write:
        (dest / name).write_text(content)
    else:
        assert (dest / name).read_text() == content, name
print(files['oracle.json'], end='')
