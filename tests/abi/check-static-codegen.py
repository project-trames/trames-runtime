#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Inspect the separately optimized ABI consumers after cargo rustc completes."""
import argparse
import hashlib
import json
from pathlib import Path
import re

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument('build', type=Path, help='Cargo target directory used to build the examples')
parser.add_argument('--out', type=Path, required=True)
args = parser.parse_args()
report = {}
for arch, opposite in [('aarch64', 'X86_64Abi'), ('amd64', 'Aarch64Abi')]:
    candidates = list(args.build.rglob(f'syscall_{arch}_codegen-*.ll'))
    if not candidates:
        parser.error(f'missing {arch} consumer; run cargo rustc --emit=llvm-ir first')
    artifact = max(candidates, key=lambda p: p.stat().st_mtime)
    ir = artifact.read_text()
    assert opposite not in ir, f'{arch} consumer references {opposite}'
    bodies = {}
    for operation in ['address', 'permissions']:
        name = f'mapping_{operation}_{arch}'
        match = re.search(r'define[^\n]*@' + name + r'\([^\n]*\).*?\n}', ir, re.S)
        assert match, name
        body = match.group()
        assert not re.search(r'\b(call|invoke|br|switch)\b', body), body
        bodies[operation] = body
    if arch == 'aarch64':
        assert 'and i64' in bodies['address'] and '72057594037927935' in bodies['address']
    else:
        assert 'ret i64 %address' in bodies['address'] and 'and i64' not in bodies['address']
    user_copy = {}
    if arch == 'aarch64':
        aliases = [line for line in ir.splitlines() if ' alias ' in line
                   and '@user_read_aarch64' in line and '@baseline_user_read_aarch64' in line]
        assert len(aliases) == 1, 'ARM user-copy factory must optimize to its direct Memory baseline'
        user_copy = {'same_as_direct_memory_read': True, 'alias_ir': aliases[0]}
        aliases = [line for line in ir.splitlines() if ' alias ' in line
                   and '@session_call_aarch64' in line and '@baseline_session_call_aarch64' in line]
        assert len(aliases) == 1, 'ARM Session entry must optimize to direct nr/argument capture'
        user_copy['session_call_same_as_direct_capture'] = True
        aliases = [line for line in ir.splitlines() if ' alias ' in line
                   and '@retained_stat_aarch64' in line and '@baseline_retained_stat_aarch64' in line]
        assert len(aliases) == 1, 'ARM retained stat must remain the original 128-byte record'
        user_copy['retained_stat_same_as_canonical_record'] = True
    else:
        match = re.search(r'define[^\n]*@user_read_amd64\([^\n]*\).*?\n}', ir, re.S)
        assert match, 'missing qualified amd64 user read'
        body = match.group()
        assert '140737488351232' in body, 'missing four-level user-address bound'
        assert '72057594037927935' not in body, 'amd64 user read contains ARM TBI masking'
        assert 'with_user' not in body, 'user-copy factory did not inline'
        user_copy = {'user_bound_present': True, 'no_arm_pointer_mask': True, 'factory_inlined': True}
    report[arch] = {
        'file': artifact.name,
        'sha256': hashlib.sha256(artifact.read_bytes()).hexdigest(),
        'opposite_abi_absent': True,
        'mapping_address_ir': bodies['address'],
        'mapping_permissions_inlined': True,
        'user_copy': user_copy,
    }
args.out.write_text(json.dumps(report, indent=2) + '\n')
print('Both ABI consumers are statically separated; mapping adapters contain no calls or branches.')
