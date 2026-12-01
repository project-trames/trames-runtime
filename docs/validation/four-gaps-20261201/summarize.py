from pathlib import Path
import json,re,statistics
r=Path('/Users/main/dev/trames');d=r/'target/local-ci/io/four-gaps-20261201';records=json.loads((d/'runs.json').read_text());assert len(records)==40 and all(x['exit']==0 for x in records)
mem={};routes={};costs=[]
for row in records:
 s=(d/(row['name']+'.log')).read_text();m=re.search(r'RESOURCE wall_seconds=(\S+) cpu_seconds=(\S+) max_rss_bytes=(\d+) exit=(\d+)',s);assert m and m[4]=='0';costs.append(dict(name=row['name'],wall_seconds=float(m[1]),cpu_seconds=float(m[2]),max_rss_bytes=int(m[3])))
 if row['case']=='route':
  values=[json.loads(x) for x in s.splitlines() if x.startswith('{')];assert len(values)==(9 if row['host']=='apple' else 18)
  for v in values:
   assert v['calls']==100000 and len(v['samples_ns'])==5
   key=(row['host'],v['backend'],v['kind'],v['fusion'],v['continuation']);routes.setdefault(key,[]).append(v['ns_per_call'])
 else:
  for line in s.splitlines():
   if not line.startswith(('B3 ','B4 ')):continue
   v=dict(re.findall(r'(\w+)=(\S+)',line));key=(row['host'],row['case'],int(v['workers']),row['raw']);mem.setdefault(key,[]).append(dict(seconds=float(v['seconds']),checksum=int(v['checksum']),operations=int(v['operations'])))
summary=dict(memory=[],route=[])
for host,case,workers,raw in mem:
 if raw:continue
 old=mem[host,case,workers,False];new=mem[host,case,workers,True];assert len(old)==len(new)==4;assert len({(x['checksum'],x['operations']) for x in old+new})==1
 a=statistics.median(x['seconds'] for x in old);b=statistics.median(x['seconds'] for x in new)
 summary['memory'].append(dict(host=host,case=case,workers=workers,legacy_seconds=a,raw_seconds=b,speedup=a/b,raw_ops_per_second=old[0]['operations']/b,legacy_samples=old,raw_samples=new))
for host,backend,kind,fusion,cont in routes:
 if fusion or cont:continue
 old=routes[host,backend,kind,False,False];fused=routes[host,backend,kind,True,False];new=routes[host,backend,kind,True,True];assert len(old)==len(fused)==len(new)==4
 a,b,c=map(statistics.median,[old,fused,new]);summary['route'].append(dict(host=host,backend=backend,kind=kind,external_ns=a,fused_external_ns=b,continuation_ns=c,speedup_from_external=a/c,speedup_from_fused_external=b/c,external_samples=old,fused_external_samples=fused,continuation_samples=new))
(d/'summary.json').write_text(json.dumps(summary,indent=2)+'\n');(d/'costs.json').write_text(json.dumps(costs,indent=2)+'\n')
for x in summary['memory']:print('memory',x['host'],x['case'],x['workers'],round(x['speedup'],4))
for x in summary['route']:print('route',x['host'],x['backend'],x['kind'],round(x['speedup_from_external'],4),round(x['speedup_from_fused_external'],4))
