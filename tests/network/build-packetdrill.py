#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Cross-build pinned packetdrill on the development host, never the test VM."""
import argparse
import difflib
import hashlib
import json
from pathlib import Path
import shlex
import shutil
import struct
import subprocess

HERE=Path(__file__).resolve().parent

def sha(p):return hashlib.sha256(p.read_bytes()).hexdigest()

def once(s,a,b):
    if s.count(a)!=1:raise ValueError('Pinned adapter context differs: '+a)
    return s.replace(a,b,1)

def adapt(s):
    marker='/* Internal private state for the netdev for purely local tests. */'
    hook='''/* Explicit software-only test transport. No Runtime feature is fabricated. */
static int software_tun(void) {
    const char *mode = getenv("PD_SOFTWARE_TUN");
    return mode && strcmp(mode, "1") == 0;
}
static void trace_packet(const char *direction, struct packet *packet) {
    const char *path = getenv("PD_PACKET_LOG");
    if (!path || !*path) return;
    FILE *out = fopen(path, "a");
    if (!out) die_perror("open packet evidence");
    struct timeval now;
    gettimeofday(&now, NULL);
    fprintf(out, "%lld.%06ld %s %u ", (long long)now.tv_sec,
            (long)now.tv_usec, direction, packet->ip_bytes);
    const unsigned char *bytes = packet_start(packet);
    for (unsigned int i = 0; i < packet->ip_bytes; ++i) fprintf(out, "%02x", bytes[i]);
    if (fputc('\\n', out) == EOF || fclose(out)) die_perror("write packet evidence");
}

'''
    s=once(s,marker,hook+marker)
    s=once(s,'ifr.ifr_flags = IFF_TUN | IFF_NO_PI | IFF_VNET_HDR;',
        'ifr.ifr_flags = IFF_TUN | IFF_NO_PI | (software_tun() ? 0 : IFF_VNET_HDR);')
    s=once(s,'TUN_F_CSUM | TUN_F_TSO4 | TUN_F_TSO6 | TUN_F_TSO_ECN;',
        'software_tun() ? 0 : TUN_F_CSUM | TUN_F_TSO4 | TUN_F_TSO6 | TUN_F_TSO_ECN;')
    begin=s.index('static void linux_tun_write(');end=s.index('#endif  /* linux */',begin)
    part=s[begin:end]
    part=once(part,'if (writev(netdev->tun_fd, vector, ARRAY_SIZE(vector)) < 0)',
        '''if (software_tun() && packet->mss) {
        errno = EOPNOTSUPP;
        die_perror("GSO script requires offload mode");
    }
    const int skip = software_tun() ? 1 : 0;
    if (writev(netdev->tun_fd, vector + skip, ARRAY_SIZE(vector) - skip) < 0)''')
    s=s[:begin]+part+s[end:]
    s=once(s,'\tlinux_tun_write(netdev, packet);','\ttrace_packet("inject", packet);\n\tlinux_tun_write(netdev, packet);')
    s=once(s,'\tlocal_netdev_read_queue(netdev, num_packets);\n\treturn status;',
        '\tif (status == STATUS_OK) trace_packet("observed", *packet);\n\tlocal_netdev_read_queue(netdev, num_packets);\n\treturn status;')
    return s

def main():
    p=argparse.ArgumentParser(description=__doc__)
    p.add_argument('--source',type=Path,required=True)
    p.add_argument('--sysroot',type=Path,required=True)
    p.add_argument('--linker',type=Path,required=True)
    p.add_argument('--target',choices=['amd64','arm64'],default='amd64')
    p.add_argument('--cc',default='/usr/bin/clang')
    p.add_argument('--out',type=Path,required=True)
    a=p.parse_args();source=a.source.resolve();out=a.out.resolve();sdk=a.sysroot.resolve()
    pin=json.loads((HERE/'packetdrill-source.json').read_text())
    actual=subprocess.check_output(['git','-C',str(source),'rev-parse','HEAD'],text=True).strip()
    if actual!=pin['revision']:p.error('Source revision differs from pin')
    if subprocess.check_output(['git','-C',str(source),'status','--porcelain','--untracked-files=no'],text=True).strip():p.error('Source has tracked edits')
    out.mkdir(parents=True,exist_ok=False);work=out/'build';shutil.copytree(source/'gtests/net/packetdrill',work)
    original=(work/'netdev.c').read_text();patched=adapt(original);(work/'netdev.c').write_text(patched)
    patch=''.join(difflib.unified_diff(original.splitlines(True),patched.splitlines(True),fromfile='upstream/netdev.c',tofile='software-tun/netdev.c'))
    (out/'software-tun.patch').write_text(patch)
    triple={'amd64':'x86_64','arm64':'aarch64'}[a.target]+'-linux-gnu'
    command=[a.cc,'--target='+triple,'--sysroot='+str(sdk),'--gcc-toolchain='+str(sdk/'usr'),'--ld-path='+str(a.linker.resolve()),'-static','-Wno-unused-command-line-argument']
    compiler=out/'cc';compiler.write_text('#!/bin/sh\nexec '+shlex.join(command)+' "$@"\n');compiler.chmod(0o755)
    cmd=['make','-f','Makefile.Linux','CC='+str(compiler),'CFLAGS=-O2 -g0 -Wall','-j6','packetdrill']
    with (out/'build.log').open('w') as log:subprocess.run(cmd,cwd=work,stdout=log,stderr=subprocess.STDOUT,check=True)
    binary=work/'packetdrill';data=binary.read_bytes()
    if data[:6]!=b'\x7fELF\x02\x01' or struct.unpack_from('<H',data,18)[0]!={'amd64':62,'arm64':183}[a.target]:p.error('Binary is not selected Linux ELF64 architecture')
    offset=struct.unpack_from('<Q',data,32)[0];size,count=struct.unpack_from('<HH',data,54)
    if any(struct.unpack_from('<I',data,offset+i*size)[0]==3 for i in range(count)):p.error('Binary must be static')
    shutil.copy2(binary,out/'packetdrill')
    record=dict(upstream=pin,target=a.target,compiler_command=command,build_command=cmd,source_sha256=sha(source/'gtests/net/packetdrill/netdev.c'),adapter_sha256=sha(work/'netdev.c'),patch_sha256=sha(out/'software-tun.patch'),binary_sha256=sha(out/'packetdrill'),compiler=subprocess.check_output([a.cc,'--version'],text=True),adapter_enabled_by='PD_SOFTWARE_TUN=1',offload_coverage=False)
    (out/'build.json').write_text(json.dumps(record,indent=2)+'\n');print(out/'packetdrill')

if __name__=='__main__':main()
