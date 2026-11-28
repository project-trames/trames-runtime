#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Independent LLVM 23 classification of the final A64 encoding regions.

The region list comes from the architectural primary/control tables, not the
production native decoder. Scalable allocations remain outside the CPU ABI.
"""
import ctypes
import hashlib
import json
from collections import Counter
from pathlib import Path
import subprocess
root=Path(__file__).resolve().parents[1]
out=root/'docs/validation/jit-no-fallback-20261128'
sysroot=Path(subprocess.check_output(['rustc','--print','sysroot'],text=True).strip())
library=next((sysroot/'lib').glob('libLLVM.so.23*'));llvm=ctypes.CDLL(str(library))
for name in ['LLVMInitializeAArch64TargetInfo','LLVMInitializeAArch64TargetMC','LLVMInitializeAArch64Disassembler']:getattr(llvm,name)()
llvm.LLVMCreateDisasmCPUFeatures.restype=ctypes.c_void_p
llvm.LLVMCreateDisasmCPUFeatures.argtypes=[ctypes.c_char_p,ctypes.c_char_p,ctypes.c_char_p,ctypes.c_void_p,ctypes.c_int,ctypes.c_void_p,ctypes.c_void_p]
llvm.LLVMDisasmInstruction.restype=ctypes.c_size_t
llvm.LLVMDisasmInstruction.argtypes=[ctypes.c_void_p,ctypes.c_void_p,ctypes.c_uint64,ctypes.c_uint64,ctypes.c_void_p,ctypes.c_size_t]
fixed=llvm.LLVMCreateDisasmCPUFeatures(b'aarch64-linux-gnu',b'generic',b'+fp-armv8,+neon',None,0,None,None)
scalable=llvm.LLVMCreateDisasmCPUFeatures(b'aarch64-linux-gnu',b'generic',b'+v9.4a,+sve,+sve2,+sme,+sme2',None,0,None,None)
def decode(context,word):
    data=ctypes.create_string_buffer(word.to_bytes(4,'little'));text=ctypes.create_string_buffer(256)
    return text.value.decode().strip() if llvm.LLVMDisasmInstruction(context,data,4,0,text,256)==4 else ''
regions=Counter();fixed_names=Counter();scalable_names=Counter();rows=set();examples={};count=0
for high in range(512):
    primary=(high>>2)&15;prefix=high>>1
    if primary not in [0,1,2,3] and prefix not in [0x55,0x56,0x57,0x76,0x77,0xf6,0xf7]:continue
    region='control-reserved' if primary in [10,11] else 'sve-space' if primary==2 else 'sme-space' if primary==0 and high>>8 else 'reserved'
    for middle in range(8192):
        word=(high<<23)|(middle<<10)|32;count+=1;regions[region]+=1
        text=decode(fixed,word)
        if text:
            name=text.split()[0];fixed_names[name]+=1
            assert name=='udf',(hex(word),text)
        text=decode(scalable,word)
        if text:
            name=text.split()[0];scalable_names[name]+=1
            assert region!='control-reserved',(hex(word),text)
            if len(examples)<96 and name not in examples:examples[name]=f'{word:08x}'
        if count%257==0:rows.add(word)
assert count==1163264
for prefix in [0x00,0x01,0x02,0x03,0x04,0x05,0x06,0x07,0x55,0x56,0x57,0x76,0x77,0x80,0x81,0xf6,0xf7]:
    for low in [0,1,31,32,1023,0xffffff]:rows.add((prefix<<24)|low)
rows.update(int(w,16) for w in examples.values())
out.mkdir(parents=True,exist_ok=True)
(out/'rejected.words').write_text(''.join(f'{w:08x}\n' for w in sorted(rows)))
report={'selector_scope':count,'complete_word_scope':count*1024,'regions':dict(regions),'fixed_profile_allocations':dict(fixed_names),'scalable_model_allocations':dict(sorted(scalable_names.items())),'scalable_examples':examples,'execution_profile':'No SVE/SME capabilities are advertised or emulated. LLVM scalable decoding identifies allocation, not supported CPU execution.','sample_words':len(rows),'llvm_library_sha256':hashlib.sha256(library.read_bytes()).hexdigest()}
(out/'oracle.json').write_text(json.dumps(report,indent=2)+'\n');print(json.dumps(report,indent=2))
