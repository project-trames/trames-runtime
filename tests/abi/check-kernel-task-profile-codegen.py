#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Check the separately optimized selected kernel task profiles."""
import argparse
import hashlib
import json
from pathlib import Path
import re

parser=argparse.ArgumentParser(description=__doc__)
parser.add_argument('--arm',type=Path,required=True)
parser.add_argument('--amd64',type=Path,required=True)
parser.add_argument('--out',type=Path,required=True)
args=parser.parse_args()
report={}
for arch,build,opposite,size in [('arm',args.arm,'X86_64UserState',816),('amd64',args.amd64,'Aarch64State',720)]:
    files=list(build.rglob('kernel_task_profile_codegen-*.ll'))
    assert files, arch
    artifact=max(files,key=lambda p:p.stat().st_mtime)
    ir=artifact.read_text()
    assert opposite not in ir, f'{arch} task consumer includes opposite state'
    asm=artifact.with_suffix('.s').read_text()
    def instructions(name):
        match=re.search(r'^_?'+name+r':[^\n]*\n(.*?)^\s*\.cfi_endproc',asm,re.M|re.S)
        assert match,name
        return match.group(1).strip()
    alias=[line for line in ir.splitlines() if ' alias ' in line and '@task_profile_arguments' in line and '@baseline_task_profile_arguments' in line]
    assert alias or instructions('task_profile_arguments')==instructions('baseline_task_profile_arguments'), arch
    layout={}
    for kind in ['state','commit','progress']:
        body=re.search(r'define[^\n]*@task_profile_'+kind+r'_bytes\([^\n]*\).*?\n}',ir,re.S).group()
        layout[kind]=int(re.search(r'ret i64 (\d+)',body).group(1))
    assert layout['state']==size,layout
    report[arch]={'file':artifact.name,'sha256':hashlib.sha256(artifact.read_bytes()).hexdigest(),
        'opposite_state_absent':True,'arguments_same_as_direct_registers':True,'layout':layout}
args.out.write_text(json.dumps(report,indent=2)+'\n')
print('Selected task states contain no opposite ISA; argument accesses match direct registers.')
