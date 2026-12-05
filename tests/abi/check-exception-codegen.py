#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Check that the existing ARM fault API adds no architecture adapter call."""
import argparse
import hashlib
import json
from pathlib import Path

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument('build', type=Path)
parser.add_argument('--out', type=Path, required=True)
args = parser.parse_args()
files = list(args.build.rglob('task_aarch64_codegen-*.ll'))
assert files, 'emit LLVM IR for the task-aarch64-codegen example first'
artifact = max(files, key=lambda p: p.stat().st_mtime)
ir = artifact.read_text()
aliases = [line for line in ir.splitlines() if ' alias ' in line
           and '@fault_queue_aarch64' in line and '@baseline_fault_queue_aarch64' in line]
assert len(aliases) == 1, 'ARM default and explicitly selected fault queue must alias'
assert 'X86_64Abi' not in ir and 'X86_64UserState' not in ir
args.out.write_text(json.dumps({'file': artifact.name,
    'sha256': hashlib.sha256(artifact.read_bytes()).hexdigest(),
    'alias': aliases[0], 'opposite_architecture_absent': True}, indent=2) + '\n')
print('ARM fault queue aliases the statically selected baseline; no x86 state in consumer.')
