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
    report[arch] = {
        'file': artifact.name,
        'sha256': hashlib.sha256(artifact.read_bytes()).hexdigest(),
        'opposite_abi_absent': True,
        'mapping_address_ir': bodies['address'],
        'mapping_permissions_inlined': True,
    }
args.out.write_text(json.dumps(report, indent=2) + '\n')
print('Both ABI consumers are statically separated; mapping adapters contain no calls or branches.')
