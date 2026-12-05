#!/usr/bin/env python3
# Extract raw-evidence.tgz under the amd64-research workspace gvisor-amd64 directory, then pass that workspace root.
from pathlib import Path
import collections,copy,gzip,json,hashlib,xml.etree.ElementTree as ET
import sys
base=Path(sys.argv[1]).resolve()
runtime=base/'runtime';old=runtime/'docs/validation/amd64-legacy-syscalls-20261204/hyperv';second=runtime/'docs/validation/amd64-gvisor-differences-20261205';out=runtime/'docs/validation/amd64-gvisor-fixtures-20261205'
def read(p):return json.loads(gzip.decompress(p.read_bytes()) if p.suffix=='.gz' else p.read_text())
def key(r):return r['suite'],r['case']
def save(n,d):(out/n).write_text(json.dumps(d,indent=2)+'\n')
native={key(r):r for r in read(old/'native-full-results.json.gz')}
latest={key(r):dict(r,source='kvm-full') for r in read(old/'kvm-full-results.json.gz')}
original_hash={s['name']:s['sha256'] for s in read(old/'kvm-full-plan.json.gz')['suites']}
for folder,names in [(old,['fixture-rerun','fcntl-dev-rerun','proc-rerun','ioctl-rerun']),(second,['differences-rerun','timeouts-release-rerun','eternal-release-rerun','differences-final-rerun','ptrace85-v4','signal-v4'])]:
 for name in names:
  for r in read(folder/(name+'-results.json.gz')):latest[key(r)]=dict(r,source=name)
previous=copy.deepcopy(latest)
known_builds={r['sha256']:r for r in [read(second/'diff-v4-build.json'),read(out/'peers-fixed-build.json'),read(out/'peers-final-build.json')]}
peer_build=read(out/'peer-fixture-build.json')
runs=['peers-native-v2','peers-kvm-v2','gates-kvm','wrongtype-native','wrongtype-kvm','diagnostics-native','diagnostics-kvm','ping-fixed','tun-diagnostic-v2-native','tun-diagnostic-v2-kvm','exec-diagnostic-final-native','exec-diagnostic-final-kvm','peers-kvm-final']
audits=[];saved={}
for name in runs:
 p=base/'gvisor-amd64'/name
 plan,rows,summary=[read(p/(n+'.json')) for n in ['plan','results','summary']]
 expected={(s['name'],case) for s in plan['suites'] for case in s['cases']}
 assert summary['complete'] and len(rows)==len(expected) and {key(r) for r in rows}==expected,name
 assert dict(collections.Counter(r['status'] for r in rows))==summary['counts']
 is_variant=bool(plan.get('diagnostic_variants'))
 if not is_variant:
  for s in plan['suites']:assert s['sha256']==original_hash[s['name']],(name,s['name'])
 cache={};count=collections.Counter()
 for r in rows:
  if r['status'] in ('passed','failed','skipped'):
   stem=r['log_stem']
   if stem not in cache:
    cases=list(ET.parse(p/'logs'/(stem+'.xml')).getroot().iter('testcase'))
    cache[stem]={c.get('classname','')+'.'+c.get('name',''):c for c in cases}
    assert len(cache[stem])==len(cases),(name,stem,'duplicate XML identity')
   c=cache[stem][r['case']]
   status='failed' if c.find('failure') is not None or c.find('error') is not None else 'skipped' if c.find('skipped') is not None else 'passed'
   assert status==r['status'],(name,key(r),status,r['status'])
   assert c.get('status','run')=='run' and c.get('result','skipped' if status=='skipped' else 'completed')==('skipped' if status=='skipped' else 'completed')
   if r['code']!=0:assert r['code']==1 and any(c.find('failure') is not None for c in cache[stem].values())
   count['xml_validated']+=1
  else: count['abnormal_retained']+=1
 saved[name]=(plan,rows)
 if plan['platform']=='kvm': assert plan['runner_sha256'] in known_builds
 if plan.get('peer_fixture_sha256'):assert plan['peer_fixture_sha256']==peer_build['tested_elf_sha256']
 snapshots=[base/'gvisor-amd64'/n for n in ['tools-peers','tools-gates','tools-diagnostics','tools-final']]
 assert any(all(hashlib.sha256((folder/filename).read_bytes()).hexdigest()==sha for filename,sha in plan['tool_sha256'].items()) for folder in snapshots),(name,'tool hash mismatch')
 audits.append(dict(name=name,platform=plan['platform'],test_on_gvisor=plan['test_on_gvisor'],variant=is_variant,selected=len(rows),counts=summary['counts'],checks=dict(count),runner_sha256=plan.get('runner_sha256'),peer_fixture_sha256=plan.get('peer_fixture_sha256'),peer_scope=plan.get('peer_scope')))
 for n in ['plan','results','summary']:(out/(name+'-'+n+'.json.gz')).write_bytes(gzip.compress((p/(n+'.json')).read_bytes(),mtime=0))
# Failed intermediate runs remain in the evidence but never supersede the final runner.
for name in ['peers-kvm-v2','wrongtype-kvm','peers-kvm-final']:
 plan,rows=saved[name]
 assert not plan.get('diagnostic_variants') and not plan['test_on_gvisor']
 for row in rows:latest[key(row)]=dict(row,source=name,runner_sha256=plan['runner_sha256'],peer_scope=plan.get('peer_scope'),peer_fixture_sha256=plan.get('peer_fixture_sha256'))
compat=copy.deepcopy(latest)
plan,rows=saved['gates-kvm']
assert plan['test_on_gvisor'] and not plan.get('diagnostic_variants')
for row in rows:compat[key(row)]=dict(row,source='gates-kvm',test_on_gvisor=True,runner_sha256=plan['runner_sha256'])
def counts(rows):return dict(collections.Counter(r['status'] for r in rows))
def snapshot(current):
 return dict(all_cases=len(current),all_counts=counts(current.values()),native_original_passed=len([r for r in native.values() if r['status']=='passed']),on_native_original_passed=counts([current[k] for k in current if native[k]['status']=='passed']),remaining=[dict(suite=k[0],case=k[1],native=native[k]['status'],trames=v) for k,v in current.items() if v['status'] in ['failed','timeout','invalid_result','no_result']])
save('comparison.json',dict(scope='original_full_baseline_plus_exact_focused_reruns_not_a_new_full_run',default_mode=snapshot(latest),with_explicit_compatibility_mode=snapshot(compat),default_changes=[dict(suite=k[0],case=k[1],before=previous[k],after=r) for k,r in latest.items() if r['status']!=previous[k]['status']],compatibility_mode_changes=[dict(suite=k[0],case=k[1],before=latest[k],after=r) for k,r in compat.items() if r['status']!=latest[k]['status']],supplemental_diagnostics_never_replace_original_elf_results=True))
save('xml-audit.json',dict(mismatches=0,runs=audits))
print(json.dumps(dict(default=snapshot(latest)['all_counts'],compat=snapshot(compat)['all_counts'],native_oracle=snapshot(compat)['on_native_original_passed']),indent=2))
