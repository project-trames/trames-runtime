#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Build a source-checked static guest client; never called recursively by Cargo."""
import argparse,hashlib,json,os,pathlib,shutil,subprocess
ROOT=pathlib.Path(__file__).resolve().parents[1]
parser=argparse.ArgumentParser(description=__doc__)
parser.add_argument('--arch',choices=['aarch64','amd64'],default='aarch64')
args=parser.parse_args()
TARGET,MACHINE=('x86_64-unknown-linux-musl',62) if args.arch=='amd64' else ('aarch64-unknown-linux-musl',183)
OUTPUT=ROOT/'target/guest-cli'
if args.arch=='amd64':OUTPUT=OUTPUT/'amd64'
OUTPUT.mkdir(parents=True,exist_ok=True)
def source_hash():
    paths=[ROOT/'Cargo.lock',ROOT/'rust-toolchain.toml']+sorted((ROOT/'crates/trames-control').rglob('*.rs'))+[ROOT/'crates/trames-control/Cargo.toml']
    h=hashlib.sha256()
    for p in sorted(paths,key=lambda p:p.relative_to(ROOT).as_posix()):
        if p.is_file():h.update(p.relative_to(ROOT).as_posix().encode()+b'\0'+p.read_bytes())
    return h.hexdigest()
def digest(p):return hashlib.sha256(p.read_bytes()).hexdigest()
def valid_elf(p):
    header=p.read_bytes()[:64]
    return len(header)==64 and header[:7]==b'\x7fELF\x02\x01\x01' and int.from_bytes(header[18:20],'little')==MACHINE
binary=OUTPUT/'trames';record=OUTPUT/'manifest.json'
if binary.is_file() and record.is_file():
    data=json.loads(record.read_text())
    if data.get('target')==TARGET and data.get('source_sha256')==source_hash() and data.get('binary_sha256')==digest(binary) and valid_elf(binary):
        print('Reused source-checked guest CLI:',binary);raise SystemExit(0)
subprocess.run(['rustup','target','add',TARGET],cwd=ROOT,check=True)
sysroot=pathlib.Path(subprocess.check_output(['rustc','--print','sysroot'],cwd=ROOT,text=True).strip())
host=next(line[6:] for line in subprocess.check_output(['rustc','-vV'],cwd=ROOT,text=True).splitlines() if line.startswith('host: '))
linker=sysroot/'lib/rustlib'/host/'bin'/('rust-lld.exe' if os.name=='nt' else 'rust-lld')
if not linker.is_file():raise SystemExit('rust-lld is required from the pinned Rust toolchain')
env=dict(os.environ)
for key in ['SDKROOT','RUSTFLAGS','CARGO_ENCODED_RUSTFLAGS','IPHONEOS_DEPLOYMENT_TARGET','MACOSX_DEPLOYMENT_TARGET']:env.pop(key,None)
env['CARGO_TARGET_'+TARGET.upper().replace('-','_')+'_LINKER']=str(linker)
env['RUSTFLAGS']='-C link-self-contained=yes -C target-feature=+crt-static -C strip=symbols'
before=source_hash()
subprocess.run(['cargo','build','--locked','--release','--target',TARGET,'-p','trames-control','--bin','trames'],cwd=ROOT,env=env,check=True)
target=pathlib.Path(env.get('CARGO_TARGET_DIR',str(ROOT/'target')))
if not target.is_absolute():target=ROOT/target
built=target/TARGET/'release/trames'
if not valid_elf(built):raise SystemExit('Expected a '+TARGET+' ELF')
if source_hash()!=before:raise SystemExit("Guest CLI sources changed during compilation; retry")
shutil.copy2(built,binary)
record.write_text(json.dumps({'target':TARGET,'source_sha256':source_hash(),'binary_sha256':digest(binary)},indent=2)+'\n')
print('Built static guest CLI:',binary)
