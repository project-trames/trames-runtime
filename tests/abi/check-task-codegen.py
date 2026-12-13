#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Check separately optimized task ABI consumers after cargo rustc completes."""
import argparse
import hashlib
import json
from pathlib import Path
import re

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument('build', type=Path)
parser.add_argument('--out', type=Path, required=True)
args = parser.parse_args()
report = {}
for arch, opposite, index in [('aarch64', 'X86_64Abi', 3), ('amd64', 'Aarch64Abi', 4)]:
    candidates = list(args.build.rglob(f'task_{arch}_codegen-*.ll'))
    assert candidates, f'compile the {arch} example with --emit=llvm-ir first'
    artifact = max(candidates, key=lambda path: path.stat().st_mtime)
    ir = artifact.read_text()
    assert opposite not in ir, f'{arch} task consumer references the opposite ABI'
    body = re.search(r'define[^\n]*@clone_tls_' + arch + r'\([^\n]*\).*?\n}', ir, re.S).group()
    assert not re.search(r'\b(call|invoke|br|switch)\b', body), body
    assert (re.search(r'getelementptr[^\n]*\bi8, ptr[^\n]*i64 ' + str(index * 8) + r'\b', body)
            or re.search(r'getelementptr[^\n]*\bi64, ptr[^\n]*i64 ' + str(index) + r'\b', body)), body
    entry = {'file': artifact.name, 'sha256': hashlib.sha256(artifact.read_bytes()).hexdigest(),
             'opposite_abi_absent': True, 'tls_argument_index': index, 'tls_accessor_ir': body}
    if arch == 'aarch64':
        aliases = [line for line in ir.splitlines() if ' alias ' in line
                   and '@child_start_aarch64' in line and '@baseline_child_start_aarch64' in line]
        assert len(aliases) == 1, 'ARM child initialization must match the direct register baseline'
        entry['same_as_direct_register_edits'] = True
        entry['alias_ir'] = aliases[0]
    else:
        # LLVM can schedule address-only GEPs differently; compare the emitted
        # machine instructions, where those definitions have no cost.
        assembly = artifact.with_suffix('.s')
        assert assembly.exists(), 'build the amd64 consumer with --emit=llvm-ir,asm'
        asm = assembly.read_text()
        def instructions(name):
            match = re.search(r'^_?' + name + r':[^\n]*\n(.*?)^\s*\.cfi_endproc', asm, re.M | re.S)
            assert match, name
            return match.group(1).strip()
        # LLVM can merge both definitions. Accept a direct alias only when
        # both the IR and the assembler name the same implementation.
        roles = 'syscall_roles_amd64'
        baseline = 'baseline_' + roles
        for alias, target in [(roles, baseline), (baseline, roles)]:
            if re.search(r'^@' + alias + r' = [^\n]*\balias\b[^\n]*, ptr @' + target + r'$', ir, re.M):
                assignment = r'_?' + alias + r'\s*=\s*_?' + target
                directive = r'\.set\s+_?' + alias + r',\s*_?' + target
                assert re.search(r'^\s*(?:' + assignment + '|' + directive + r')\s*$', asm, re.M), alias
                native = instructions(target)
                entry['syscall_roles_alias'] = alias
                break
        else:
            native = instructions(roles)
            assert native == instructions(baseline), 'amd64 roles add machine instructions'
        entry['syscall_roles_identical_machine_code'] = True
        entry['syscall_roles_assembly'] = native
        body = re.search(r'define[^\n]*@child_start_amd64\([^\n]*\).*?\n}', ir, re.S).group()
        assert '140737488351232' in body or '140737488351231' in body, body
        assert 'ChildStartFor' not in body and 'CloneRegisters' not in body, body
        entry['tls_range_check_inlined'] = True
    report[arch] = entry
args.out.write_text(json.dumps(report, indent=2) + '\n')
print('Task ABIs are statically separated; ARM child initialization aliases direct register edits.')
