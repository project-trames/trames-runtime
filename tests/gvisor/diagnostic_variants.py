#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Build explicitly labelled diagnostics beside immutable upstream ELFs.

These variants fix upstream prerequisites/result production, not Runtime
semantics. They must never replace baseline identities in a comparison overlay.
"""
import argparse
import difflib
import hashlib
import json
import os
from pathlib import Path
import shlex
import shutil
import subprocess


def digest(p):
    return hashlib.sha256(p.read_bytes()).hexdigest()


def replace_once(text, before, after):
    if text.count(before) != 1:
        raise ValueError('Pinned source differs at diagnostic patch: '+before)
    return text.replace(before, after, 1)


def changed(suite, text):
    if suite == 'packet_mmap':
        needle='  std::string kMessage = "123abc" + std::string(1000, \'*\');'
        return replace_once(text,needle,'''  // Conventional recvfrom of a truncated ring capture requires COPY_THRESH.
  int copy_threshold = 1;
  ASSERT_THAT(setsockopt(mmap_sock.get(), SOL_PACKET, PACKET_COPY_THRESH,
                         &copy_threshold, sizeof(copy_threshold)), SyscallSucceeds());
'''+needle)
    if suite == 'tuntap':
        start=text.index('TEST_F(TuntapTest, TUNNoPacketInfo) {')
        end=text.index('\n}\n',start)+3
        body=text[start:end]
        body=replace_once(body,'  EXPECT_EQ(link.flags & IFF_MULTICAST, IFF_MULTICAST);',
            '''  EXPECT_EQ(link.flags & IFF_MULTICAST, IFF_MULTICAST);
  // Address assignment alone does not bring the interface up on Linux.
  ASSERT_NO_ERRNO(LinkChangeFlags(link.index, IFF_UP, IFF_UP));''')
        body=replace_once(body,
            """    EXPECT_THAT(read(fd.get(), &ping_resp, sizeof(ping_req)),
                SyscallSucceedsWithValue(sizeof(ping_req)));""",
            """    ssize_t received = read(fd.get(), &ping_resp, sizeof(ping_req));
    // Bringing a Linux interface up may also emit IPv6 link-local control
    // traffic. This case asserts an IPv4 ICMP exchange, not an empty IPv6 link.
    if (received > 0 &&
        (reinterpret_cast<const unsigned char*>(&ping_resp)[0] >> 4) != 4) {
      continue;
    }
    EXPECT_THAT(received, SyscallSucceedsWithValue(sizeof(ping_req)));""")
        return text[:start]+body+text[end:]
    if suite == 'exec_binary':
        return replace_once(text,'syscall(SYS_process_vm_readv, child, &local, 1, &remote, 1, 0);',
            'syscall(SYS_process_vm_readv, child, &local, 1UL, &remote, 1UL, 0UL);')
    if suite == 'fault':
        text=replace_once(text,'    exit(0);','    exit(::testing::Test::HasFailure() ? 1 : 0);')
        start=text.index('TEST(FaultTest, InRange) {');end=text.index('\n}\n',start)+3
        body=text[start:end];body=body[body.index('{')+1:body.rfind('}')]
        replacement='''TEST(FaultTest, InRange) {
  // Let the parent finish the original case and emit complete GTest XML.
  // The child's original handler assertions determine its exit status.
  ASSERT_EXIT({'''+body+'''
    _exit(126);  // Fault must reach the original handler, never return.
  }, ::testing::ExitedWithCode(0), "");
}
'''
        return text[:start]+replacement+text[end:]
    raise ValueError(suite)


def main():
    p=argparse.ArgumentParser(description=__doc__)
    p.add_argument('--workspace',type=Path,required=True,help='Existing gvisor-amd64 prepared build/export directory')
    p.add_argument('--out',type=Path,required=True)
    p.add_argument('--suites', nargs='+', choices=['exec_binary','packet_mmap','tuntap','fault'], default=['exec_binary','packet_mmap','tuntap','fault'])
    a=p.parse_args();root=a.workspace.resolve();out=a.out.resolve();out.mkdir(parents=True,exist_ok=False)
    cache=(root/'build/CMakeCache.txt').read_text().splitlines()
    ninja=next(line.split('=',1)[1] for line in cache if line.startswith('CMAKE_MAKE_PROGRAM:'))
    compdb=json.loads(subprocess.check_output([ninja,'-C',str(root/'build'),'-t','compdb']))
    original=root/'export';shutil.copytree(original/'bin',out/'bin',copy_function=os.link,symlinks=True)
    build=json.loads((original/'build-record.json').read_text())
    inventory=json.loads((root/'inventory.json').read_text())
    if (original/'expanded.json').is_file():shutil.copy2(original/'expanded.json',out/'expanded.json')
    records=[]
    for suite in a.suites:
        source=root/'source/test/syscalls/linux'/(suite+'.cc')
        before=source.read_text();after=changed(suite,before)
        variant=out/(suite+'.cc');variant.write_text(after)
        patch=''.join(difflib.unified_diff(before.splitlines(True),after.splitlines(True),
            fromfile='original/'+suite+'.cc',tofile='diagnostic/'+suite+'.cc'))
        (out/(suite+'.patch')).write_text(patch)
        compile=next(c for c in compdb if c['file']==str(source))
        obj=out/(suite+'.o');cmd=shlex.split(compile['command'])
        for flag,value in [('-o',str(obj)),('-MF',str(obj)+'.d'),('-MT',str(obj))]:
            cmd[cmd.index(flag)+1]=value
        cmd[cmd.index(str(source))]=str(variant)
        subprocess.run(cmd,cwd=root/'build',check=True)
        lines=subprocess.check_output([ninja,'-C',str(root/'build'),'-t','commands',suite+'_test'],text=True).splitlines()
        link=shlex.split(lines[-1]);assert link[:2]==[':','&&'] and link[-2:]==['&&',':']
        link=link[2:-2];link[link.index(compile['output'])]=str(obj)
        binary=out/'bin'/(suite+'_test');binary.unlink()  # never truncate a hard-linked baseline ELF
        link[link.index('-o')+1]=str(binary)
        subprocess.run(link,cwd=root/'build',check=True)
        record=dict(suite=suite,source_sha256=digest(source),diagnostic_source_sha256=digest(variant),
                    original_elf_sha256=digest(original/'bin'/(suite+'_test')),diagnostic_elf_sha256=digest(binary),
                    compile_command=cmd,link_command=link,patch=patch)
        records.append(record)
        for row in build['binaries']:
            if row['suite']==suite:row.update(sha256=digest(binary),bytes=binary.stat().st_size)
        for row in inventory['groups']:
            if row['suite']==suite:row['sha256']=digest(binary)
    build['diagnostic_variants']=records
    inventory['diagnostic_variants']=records
    (out/'build-record.json').write_text(json.dumps(build,indent=2)+'\n')
    (out/'inventory.json').write_text(json.dumps(inventory,indent=2)+'\n')
    (out/'variants.json').write_text(json.dumps(dict(baseline_replacement_allowed=False,variants=records),indent=2)+'\n')
    print(out)


if __name__=='__main__':main()
