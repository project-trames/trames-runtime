#!/usr/bin/env python3
# Reproduce from the amd64-research workspace with both evidence archives extracted into gvisor-amd64.
from pathlib import Path
import json,gzip,collections,xml.etree.ElementTree as ET,hashlib
import sys
base=Path(sys.argv[1]).resolve()
out=base/'runtime/docs/validation/amd64-gvisor-differences-20261205'
prior=base/'runtime/docs/validation/amd64-legacy-syscalls-20261204/hyperv'
def read(p):
    return json.loads(gzip.decompress(p.read_bytes()) if p.suffix=='.gz' else p.read_text())
def key(r):return r['suite'],r['case']
def save(n,d): (out/n).write_text(json.dumps(d,indent=2)+'\n')
native={key(r):r for r in read(prior/'native-full-results.json.gz') if r['status']=='passed'}
original=read(prior/'kvm-full-plan.json.gz');hashes={s['name']:s['sha256'] for s in original['suites']}
latest={key(r):dict(r,source='kvm-full') for r in read(prior/'kvm-full-results.json.gz')}
for name in ['fixture-rerun','fcntl-dev-rerun','proc-rerun','ioctl-rerun']:
    for r in read(prior/(name+'-results.json.gz')): latest[key(r)]=dict(r,source=name)
old=read(prior/'repair-overlay.json')
assert dict(collections.Counter(latest[k]['status'] for k in native))==old['latest_verified_counts']
runs=[('differences-rerun','diff-fixed'),('timeouts-release-rerun','diff-fixed'),('eternal-release-rerun','diff-fixed'),('differences-final-rerun','diff-final'),('ptrace85-v4','diff-v4'),('signal-v4','diff-v4')]
changes=[];audits=[]
for run,build in runs:
    path=base/'gvisor-amd64'/run
    p=read(path/'plan.json');rows=read(path/'results.json');summary=read(path/'summary.json')
    record=read(out/({'diff-fixed':'diff-fixed-build.json','diff-final':'diff-final-build.json','diff-v4':'diff-v4-build.json'}[build]))
    assert p['runner_sha256']==record['sha256']
    expected={(s['name'],c) for s in p['suites'] for c in s['cases']}
    assert len(rows)==len(expected) and {key(r) for r in rows}==expected and summary['complete']
    for s in p['suites']: assert s['sha256']==hashes[s['name']],s['name']
    audit=collections.Counter();xml_cache={};delta=[]
    for r in rows:
        if r['status'] in ['passed','failed','skipped']:
            stem=r['log_stem']
            if stem not in xml_cache:
                root=ET.parse(path/'logs'/(stem+'.xml')).getroot()
                xml_cache[stem]={c.get('classname')+'.'+c.get('name'):c for c in root.iter('testcase')}
            c=xml_cache[stem][r['case']]
            status='failed' if c.find('failure') is not None or c.find('error') is not None else 'skipped' if c.find('skipped') is not None or c.get('result')=='skipped' else 'passed'
            assert r['status']==status,(run,key(r),status,r['status'])
            if r['code']!=0: assert r['code']==1 and any(c.find('failure') is not None for c in xml_cache[stem].values())
            audit['xml_validated_cases']+=1
        else: audit['abnormal_retained']+=1
        k=key(r);before=latest[k]
        meta=dict(r,source=run,runner_sha256=p['runner_sha256'],runtime=record['runtime'],product_revision=record['product_revision'],profile='release',elf_sha256=hashes[r['suite']],cpus=p['cpus'],memory_mib=p['memory_mib'])
        if k in native and before['status']!=r['status']:
            delta.append(dict(suite=k[0],case=k[1],before=before,after=meta))
        latest[k]=meta
    changes.extend(delta)
    audits.append(dict(run=run,selected=len(rows),counts=summary['counts'],audit=dict(audit),native_passing_changes=len(delta),runtime=record['runtime'],product_revision=record['product_revision'],runner_sha256=p['runner_sha256']))
    for n in ['plan','results','summary']:
        (out/(run+'-'+n+'.json.gz')).write_bytes(gzip.compress((path/(n+'.json')).read_bytes(),mtime=0))
counts=dict(collections.Counter(latest[k]['status'] for k in native))
remaining=[dict(suite=k[0],case=k[1],native=native[k],trames=latest[k]) for k in native if latest[k]['status']!='passed']
save('repair-overlay.json',dict(scope='full_baseline_plus_exact_case_reruns_not_a_second_full_run',prior_overlay=str(prior.relative_to(base/'runtime'))+'/repair-overlay.json',native_passed=len(native),prior_counts=old['latest_verified_counts'],latest_verified_counts=counts,strict_pass_fraction=counts['passed']/len(native),runs=audits,changes=changes,remaining=remaining))
save('xml-audit.json',dict(runs=audits,mismatches=0))
print(counts);print('remaining',len(remaining));print('fraction',counts['passed']/len(native))
