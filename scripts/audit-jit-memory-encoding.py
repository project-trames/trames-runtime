#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Independent LLVM 23 disassembly audit of the complete load/store selectors.

Allocated instructions outside the shared CPU profile and architectural
constrained-overlap choices are recorded separately from invalid admissions.
"""
import argparse
from collections import Counter
import ctypes
import hashlib
import json
from pathlib import Path
import subprocess
parser=argparse.ArgumentParser(description=__doc__)
parser.add_argument('admitted',type=Path)
parser.add_argument('--output',type=Path,required=True)
args=parser.parse_args()
sysroot=Path(subprocess.check_output(['rustc','--print','sysroot'],text=True).strip())
library=next((sysroot/'lib').glob('libLLVM.so.23*'))
llvm=ctypes.CDLL(str(library))
for name in ['LLVMInitializeAArch64TargetInfo','LLVMInitializeAArch64TargetMC','LLVMInitializeAArch64Disassembler']:getattr(llvm,name)()
llvm.LLVMCreateDisasmCPUFeatures.restype=ctypes.c_void_p
llvm.LLVMCreateDisasmCPUFeatures.argtypes=[ctypes.c_char_p,ctypes.c_char_p,ctypes.c_char_p,ctypes.c_void_p,ctypes.c_int,ctypes.c_void_p,ctypes.c_void_p]
llvm.LLVMDisasmInstruction.restype=ctypes.c_size_t
llvm.LLVMDisasmInstruction.argtypes=[ctypes.c_void_p,ctypes.c_void_p,ctypes.c_uint64,ctypes.c_uint64,ctypes.c_void_p,ctypes.c_size_t]
features='+v9.4a,+pauth,+mte,+lse128,+lor'
context=llvm.LLVMCreateDisasmCPUFeatures(b'aarch64-linux-gnu',b'generic',features.encode(),None,0,None,None)
admitted={int(s.split()[0],16) for s in args.admitted.read_text().splitlines()}
invalid=[];unadmitted=[];valid=Counter();unknown=Counter();examined=0;cohort=set()
for high in range(512):
    if (high>>2)&15 not in [4,6,12,14]:continue
    for middle in range(8192):
        word=(high<<23)|(middle<<10)|(1<<5);examined+=1
        data=ctypes.create_string_buffer(word.to_bytes(4,'little'));out=ctypes.create_string_buffer(256)
        decoded=llvm.LLVMDisasmInstruction(context,data,4,0,out,256)==4
        assembly=out.value.decode().strip()
        if word in admitted:
            if not decoded:invalid.append(word)
            else:
                mnemonic=assembly.split()[0]
                if valid[mnemonic]==0 or examined%257==0:cohort.add(word)
                valid[mnemonic]+=1
        elif decoded:
            unadmitted.append((word,assembly));unknown[assembly.split()[0]]+=1
assert examined==1048576
root=Path(__file__).resolve().parents[1]
for category in ['jit-abstract-memory-20261128','jit-special-memory-20261128','jit-compatibility-20261128','jit-exclusive-20261128']:
    fixture=root/'docs/validation'/category/'category.words'
    if fixture.exists():
        cohort.update(int(line.split()[0],16) for line in fixture.read_text().splitlines() if int(line.split()[0],16)&0x0a000000==0x08000000)
args.output.mkdir(parents=True,exist_ok=True)
(args.output/'codegen.words').write_text(''.join(f'{w:08x}\n' for w in sorted(cohort)))
(args.output/'invalid.words').write_text(''.join(f'{w:08x}\n' for w in invalid))
(args.output/'allocated-unadmitted.words').write_text(''.join(f'{w:08x} {s}\n' for w,s in unadmitted))
unadmitted_reasons=Counter()
for word,assembly in unadmitted:
    name=assembly.split()[0]
    if name in ['ldlar','ldlarb','ldlarh','stllr','stllrb','stllrh']:
        reason='host_sanitized_lor_unavailable'
    elif name.startswith('setg'):
        reason='allocation_tag_ownership_unadvertised'
    elif name in ['ldgm','stgm','stzgm']:
        reason='privileged_block_tags_unadvertised'
    elif name.startswith(('swpp','ldclrp','ldsetp')):
        assert word&31==(word>>16)&31
        reason='overlapping_lse128_operands'
    elif name.startswith(('stxp','stlxp','stxr','stlxr')):
        status=(word>>16)&31
        registers={(word>>5)&31,word&31}
        if name.startswith(('stxp','stlxp')):registers.add((word>>10)&31)
        assert status!=31 and status in registers
        reason='constrained_exclusive_status_overlap'
    else:
        raise AssertionError(f'Unclassified LLVM allocation {word:08x} {assembly}')
    unadmitted_reasons[reason]+=1
report={'codegen_cohort':len(cohort),'selectors':examined,'admitted':len(admitted),'invalid_admissions':len(invalid),'allocated_unadmitted':len(unadmitted),'unadmitted_reasons':dict(unadmitted_reasons),'admitted_mnemonics':dict(sorted(valid.items())),'unadmitted_mnemonics':dict(sorted(unknown.items())),'features':features,'llvm_library_sha256':hashlib.sha256(library.read_bytes()).hexdigest(),'admitted_sha256':hashlib.sha256(args.admitted.read_bytes()).hexdigest()}
(args.output/'oracle.json').write_text(json.dumps(report,indent=2)+'\n')
print(json.dumps(report,indent=2))
assert not invalid, f'{len(invalid)} invalid native admissions; see invalid.words'
