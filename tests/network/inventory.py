#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Audit network capabilities and every network-related gVisor skip, read-only."""
import argparse
import collections
import gzip
import hashlib
import importlib.util
import json
from pathlib import Path
import re
import subprocess

HERE=Path(__file__).resolve().parent
ROOT=HERE.parents[1]
# Reviewed group-name policy, not a claim that generic I/O tests are all networking.
PREFIXES=('socket','tcp','udp','icmp','ping','packet','netlink','netfilter','tuntap','bridge')
GROUPS={'bind','connect','accept_bind','accept_bind_stream','bind_external','connect_external','pipe_external','recv','send','recvmmsg','sendmmsg','multicast','iptables','iptable_nat','nftables'}
RELATED={'epoll','poll','ppoll','pselect','select','sendfile','splice','readv','writev','io_uring','fcntl','ioctl','shutdown'}
SOCKET_CALLS={'socket','socketpair','bind','listen','accept','accept4','connect','getsockname','getpeername','sendto','recvfrom','sendmsg','recvmsg','sendmmsg','recvmmsg','shutdown','setsockopt','getsockopt'}

def read(p):return json.loads(gzip.decompress(p.read_bytes()) if p.suffix=='.gz' else p.read_text())
def key(r):return r['suite'],r['case']
def sha(p):return hashlib.sha256(p.read_bytes()).hexdigest()
def network(name):return name.startswith(PREFIXES) or name in GROUPS

def gate(reason):
    if any(s in reason for s in ['IsRunningOnGvisor','GvisorPlatform()','IsRunningWithHostinet']):return 'platform_mode_requires_semantic_review'
    if 'version.major' in reason:return 'release_version_gate'
    if 'GetParam()' in reason or 'requires SOCK_' in reason:return 'parameter_inapplicable_or_needs_review'
    if any(s in reason for s in ['HaveCapability','HaveCaps','HaveRaw','HavePacket','IsRoot()']):return 'capability_or_environment_gate'
    return 'unclassified_requires_review'

def latest():
    d=ROOT/'docs/validation';first=d/'amd64-legacy-syscalls-20261204/hyperv'
    result={key(r):dict(r,evidence='kvm-full') for r in read(first/'kvm-full-results.json.gz')}
    sources=[first/'kvm-full-results.json.gz']
    for folder,names in [(first,['fixture-rerun','fcntl-dev-rerun','proc-rerun','ioctl-rerun']),(d/'amd64-gvisor-differences-20261205',['differences-rerun','timeouts-release-rerun','eternal-release-rerun','differences-final-rerun','ptrace85-v4','signal-v4']),(d/'amd64-gvisor-fixtures-20261205',['peers-kvm-v2','wrongtype-kvm','peers-kvm-final','gates-kvm'])]:
        for name in names:
            p=folder/(name+'-results.json.gz');sources.append(p)
            for r in read(p):result[key(r)]=dict(r,evidence=str(p.relative_to(ROOT)))
    return result,{str(p.relative_to(ROOT)):sha(p) for p in sources}

def anchor(ref):
    p=ROOT/ref['path'];text=p.read_text();at=text.find(ref['anchor'])
    if at<0:raise ValueError('Capability source anchor changed: '+ref['path']+' '+ref['anchor'])
    return dict(ref,line=text[:at].count('\n')+1,sha256=sha(p))

def context(source,reason):
    match=re.search(r'(test/[^:\n]+):(\d+)',reason)
    if not match:return None
    p=source/match[1]
    if not p.is_file():return None
    n=int(match[2]);lines=p.read_text().splitlines()
    return dict(path=match[1],line=n,sha256=sha(p),context='\n'.join(lines[max(0,n-5):n+5]))

def main():
    p=argparse.ArgumentParser(description=__doc__)
    p.add_argument('--gvisor-workspace',type=Path,required=True)
    p.add_argument('--amd64-header',type=Path,required=True)
    p.add_argument('--out',type=Path,required=True)
    a=p.parse_args();a.out.mkdir(parents=True,exist_ok=True)
    inv=read(a.gvisor_workspace/'inventory.json');hashes={g['suite']:g['sha256'] for g in inv['groups']}
    rows,sources=latest();selected=[r for r in rows.values() if network(r['suite'])]
    skips=[]
    for r in selected:
        if r['status']!='skipped':continue
        reason='\n'.join(r.get('messages',[]))
        skips.append(dict(suite=r['suite'],case=r['case'],reason=reason,classification=gate(reason),source=context(a.gvisor_workspace/'source',reason),evidence=r['evidence'],implementation_missing=None))
    policy=read(HERE/'skip-policy.json')
    sites={(r['path'],r['line']):r for r in policy['sites']}
    for row in skips:
        ref=row['source'];site=sites.get((ref['path'],ref['line'])) if ref else None
        if site is None or site['source_sha256']!=ref['sha256'] or site['gate']!=row['reason'].split('\n',1)[1].strip():
            raise ValueError('Skip policy requires source/condition review: '+row['case'])
        row['review_decision']=site['decision'];row['review_note']=site['review_note']
    groups=[]
    for name in sorted({r['suite'] for r in selected}):
        subset=[r for r in selected if r['suite']==name]
        groups.append(dict(name=name,sha256=hashes[name],cases=len(subset),counts=dict(collections.Counter(r['status'] for r in subset))))
    caps=read(HERE/'capabilities.json')
    for feature in caps['features']:feature['source']=anchor(feature['source'])
    module_spec=importlib.util.spec_from_file_location('entry_audit',ROOT/'scripts/audit-syscall-entries.py');module=importlib.util.module_from_spec(module_spec);module_spec.loader.exec_module(module)
    entry=module.audit(ROOT,a.amd64_header)
    calls={arch:[r for r in entry[arch]['syscalls'] if r['name'] in SOCKET_CALLS] for arch in ['aarch64','amd64']}
    for arch,items in calls.items():
        if {r['name'] for r in items}!=SOCKET_CALLS:raise ValueError('Incomplete socket name inventory: '+arch)
    report=dict(schema_version=1,revision=subprocess.check_output(['git','-C',str(ROOT),'rev-parse','HEAD'],text=True).strip(),scope='reviewed group-name selection including Unix IPC; generic I/O related groups are listed separately',counts=dict(collections.Counter(r['status'] for r in selected)),groups=groups,skips=skips,skip_classes=dict(collections.Counter(r['classification'] for r in skips)),skip_review=dict(collections.Counter(r['review_decision'] for r in skips)),related_groups=sorted(g['suite'] for g in inv['groups'] if g['suite'] in RELATED),socket_entries=calls,capabilities=caps,source_receipts=sources,limitations=['Mixed-revision baseline plus exact reruns, not a fresh full run.','An entrypoint does not prove full option/protocol semantics.','A skip is not automatically an implementation gap.','Userspace-kernel mode may assert gVisor-specific behavior; compare against Linux before changing Runtime.'])
    (a.out/'inventory.json').write_text(json.dumps(report,indent=2)+'\n')
    candidates=[dict(name=g['name'],sha256=g['sha256'],cases=[r['case'] for r in skips if r['suite']==g['name'] and r['classification']=='platform_mode_requires_semantic_review']) for g in groups]
    candidates=[g for g in candidates if g['cases']]
    (a.out/'mode-gated-selection.json').write_text(json.dumps(dict(schema_version=1,scope='diagnostic only; not evidence of missing implementation',suites=candidates),indent=2)+'\n')
    lines=['# Network implementation and coverage inventory','',report['scope'],'','This is a source/record audit, not packet-level conformance certification.','', '| Feature | Implementation | Scope | Source |','| --- | --- | --- | --- |']
    for c in caps['features']:
        ref=c['source'];lines.append(f"| {c['feature']} | {c['implementation']} | {c['scope']} | {ref['path']}:{ref['line']} |")
    lines+=['','## Socket syscall entries','']
    for arch,items in calls.items():lines.append(f"- {arch}: {sum(r['entry_found'] for r in items)}/{len(items)} named socket entrypoints. Presence only; restrictions above still apply.")
    lines+=['','## Saved gVisor coverage','',f"{len(groups)} reviewed groups, {len(selected)} cases: {report['counts']}.",'',f"Reviewed skip decisions: {report['skip_review']}.",'','See skip-review.md and inventory.json for every exact skip, reviewed decision and original source context. Candidates require Linux calibration; they are not a blanket enable-list.']
    (a.out/'inventory.md').write_text('\n'.join(lines)+'\n')
    details=['# Reviewed skipped network cases','', 'No skip is reclassified as a passing test or an implementation gap merely from its gate.','']
    for site in policy['sites']:
        matches=[r for r in skips if r['source']['path']==site['path'] and r['source']['line']==site['line']]
        details += [f"## {site['path']}:{site['line']} ({len(matches)} cases)", '', site['decision']+': '+site['review_note'],'', 'Gate: '+site['gate'],'']
        details += ['- '+r['suite']+' / '+r['case'] for r in matches]
        details += ['']
    (a.out/'skip-review.md').write_text('\n'.join(details)+'\n')
    print(json.dumps(dict(groups=len(groups),cases=len(selected),counts=report['counts'],skip_classes=report['skip_classes'],socket_entries={k:sum(r['entry_found'] for r in v) for k,v in calls.items()}),indent=2))

if __name__=='__main__':main()
