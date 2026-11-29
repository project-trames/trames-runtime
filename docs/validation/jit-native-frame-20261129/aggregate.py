from pathlib import Path
import json,re,statistics,hashlib
r=Path(__file__).resolve().parent
cases={1:{},4:{}}
for p in sorted(r.glob('final-gzip-*.json')):
 label=p.stem.removeprefix('final-gzip-');d=json.loads(p.read_text())
 if isinstance(d,list):rows=d
 else:
  parts=re.split(r'CASE-(1|4)\r\n',d['transcript']);assert len(parts)==5,label
  rows=[]
  for i in [1,3]:
   copies=int(parts[i]);s=parts[i+1];timers=[json.loads(x) for x in re.findall(r'\{"elapsed_ns":\d+,"wait_status":\d+\}',s)]
   assert len(timers)==4 and all(x['wait_status']==0 for x in timers),(label,timers)
   rows.append({'copies':copies,'output_bytes':int(re.search(r'\s+(\d+) /tmp/host-cost.gz',s).group(1)),'output_sha256':re.search(r'([0-9a-f]{64})\s+/tmp/host-cost.gz',s).group(1),'samples_ns':[x['elapsed_ns'] for x in timers]})
 for row in rows:cases[row['copies']][label]=row
summary=[]
for copies,lanes in cases.items():
 assert len({(x['output_bytes'],x['output_sha256']) for x in lanes.values()})==1
 med={}
 for family,labels in {'native':['native-before','native-after'],'baseline':['baseline','baseline-repeat'],'candidate':['candidate','candidate-repeat'],'rx_alias':['rx-alias']}.items():
  med[family]=statistics.median(sum([lanes[x]['samples_ns'][1:] for x in labels],[]))
 summary.append({'copies':copies,'input_bytes':919304*copies,'medians_ns':med,'candidate_over_native':med['candidate']/med['native'],'baseline_over_native':med['baseline']/med['native'],'elapsed_reduction':1-med['candidate']/med['baseline'],'output_bytes':next(iter(lanes.values()))['output_bytes'],'output_sha256':next(iter(lanes.values()))['output_sha256'],'lanes':lanes})
(r/'gzip-summary.json').write_text(json.dumps(summary,indent=2)+'\n')
for row in summary:print('gzip',row['copies'],row['medians_ns'],'ratio',round(row['candidate_over_native'],3),'reduction',round(row['elapsed_reduction']*100,2))
d=json.loads((r/'micro.json').read_text());cells={}
for process in d['records']:
 for row in process['rows']:cells.setdefault((row['backend'],row['mode'],row['workload']),[]).append(row['median_ns'])
agg=[{'backend':b,'mode':m,'workload':w,'median_ns':statistics.median(v),'process_medians_ns':v} for (b,m,w),v in cells.items()]
for row in agg:
 if row['mode']=='private' or row['backend']=='native':print('micro',row['backend'],row['mode'],row['workload'],row['median_ns'])
(r/'micro-summary.json').write_text(json.dumps(agg,indent=2)+'\n')
