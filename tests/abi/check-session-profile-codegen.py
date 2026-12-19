#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Check the actual Session user-copy factory and profile-only retained storage."""
import argparse
import hashlib
import json
from pathlib import Path
import re

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument('--arm', type=Path, required=True)
parser.add_argument('--amd64', type=Path, required=True)
parser.add_argument('--out', type=Path, required=True)
args = parser.parse_args()
report = {}
for arch, root, size in [('arm', args.arm, 8), ('amd64', args.amd64, 8)]:
    files = list(root.rglob('session_profile_codegen-*.ll'))
    assert files, arch
    artifact = max(files, key=lambda p: p.stat().st_mtime)
    ir = artifact.read_text()
    def body(name):
        match = re.search(r'define[^\n]*@' + name + r'\([^\n]*\).*?\n}', ir, re.S)
        assert match, name
        return match.group()
    assert f'ret i64 {size}' in body('session_context_bytes')
    if arch == 'arm':
        assert any(' alias ' in line and '@session_user_read' in line
                   and '@baseline_session_user_read' in line for line in ir.splitlines())
        assert 'ret i1 false' in body('session_native_wire')
        assert any(' alias ' in line and '@session_record_lock_prepare' in line
                   and '@baseline_record_lock_prepare' in line for line in ir.splitlines())
    else:
        read = body('session_user_read')
        assert '140737488351232' in read
        assert '72057594037927935' not in read
    report[arch] = {'sha256': hashlib.sha256(artifact.read_bytes()).hexdigest(),
                    'context_bytes': size, 'user_factory_verified': True}
args.out.write_text(json.dumps(report, indent=2) + '\n')
print('Actual Session factory: ARM aliases direct read with one pending pointer; amd64 retains native pointer rules.')
