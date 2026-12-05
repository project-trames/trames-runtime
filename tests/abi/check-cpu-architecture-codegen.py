#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Check the actual ARM interpreter contract, without executing guest code."""
import argparse
import hashlib
import json
from pathlib import Path

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument('build', type=Path)
parser.add_argument('--out', type=Path, required=True)
args = parser.parse_args()
files = list(args.build.rglob('cpu_architecture_codegen-*.ll'))
assert files, 'build the cpu-architecture-codegen example with --emit=llvm-ir first'
artifact = max(files, key=lambda path: path.stat().st_mtime)
ir = artifact.read_text()
assert 'X86_64Abi' not in ir and 'X86_64UserState' not in ir, 'ARM consumer includes x86 state'
aliases = {}
for name in ['cpu_checkpoint_aarch64', 'context_result_aarch64', 'cpu_single_step_aarch64',
             'cpu_syscall_roles_aarch64']:
    matches = [line for line in ir.splitlines() if ' alias ' in line
               and '@' + name in line and '@baseline_' + name in line]
    assert len(matches) == 1, f'{name} must be the same LLVM function as its direct baseline'
    aliases[name] = matches[0]
args.out.write_text(json.dumps({'file': artifact.name,
    'sha256': hashlib.sha256(artifact.read_bytes()).hexdigest(),
    'opposite_architecture_absent': True, 'same_as_direct_baseline': aliases}, indent=2) + '\n')
print('ARM checkpoint and result operations alias their direct baselines; no x86 state in consumer.')
