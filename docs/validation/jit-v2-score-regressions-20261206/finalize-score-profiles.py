#!/usr/bin/env python3
import collections,datetime,hashlib,json,pathlib,re,sys,time
root=pathlib.Path('/tmp')
for version in ['current','previous']:
 out=root/f'jit2-score-regressions-{version}';events=[json.loads(l) for l in (out/'events.jsonl').read_text().splitlines()]
 summary=json.loads((out/'summary.json').read_text());assert summary['completed'] and summary['exit']==0 and len(summary['observed'])==7
 text=(out/'console.log').read_text(errors='replace');assert '\nLINUX_GEEKBENCH_DONE:0' in text
 clean=re.sub(r'https://browser\.geekbench\.com/v6/cpu/\d+/claim\?key=[^\\\s"<>]+','[claim link redacted]',text);assert '/claim?key=' not in clean
 (out/'console-redacted.log').write_text(clean)
 assert sum(r['kind']=='stage' for r in events)==32
 stages=[]
 for event in events:
  if event['kind']!='profile_started':continue
  directory=pathlib.Path(event['directory']);v=json.loads((directory/'analysis.json').read_text());counts=collections.Counter();stamps=[]
  for line in (directory/'samples.txt').read_text().splitlines():
   m=re.match(r'(\d+)/(\d+)\s+(\S+):\s+([0-9a-f]+)\s+(.*?)\s+\(([^()]*)\)\s*$',line)
   if m:counts[m[5]]+=1;stamps.append(float(m[3]))
  assert sum(counts.values())==v['samples']
  table={}
  for line in (directory/'stat.csv').read_text().splitlines():
   p=line.split(';')
   if len(p)>=3 and not line.startswith('#'):
    try:table[p[2]]=float(p[0])
    except ValueError:pass
  assert 'Total Lost Samples: 0' in (directory/'flat.txt').read_text()
  selected={key:round(100*sum(c for s,c in counts.items() if term in s)/v['samples'],3) for key,term in [('frame_slow','View>::frame_slow'),('arena_sync','Arena>::sync'),('cache_validate','Cache>::validate'),('code_identity','CpuMemory>::instruction_sharing_identity'),('cpu_step','trames_interpreter::Cpu>::step'),('futex_wakeup','try_to_wake_up'),('socket_wakeup','__wake_up_sync_key'),('schedule_finish','finish_task_switch'),('profiler_clock','arch_counter_get_cntpct'),('sysconf','__sysconf')]}
  duration=max(stamps)-min(stamps)
  window=dict(perf_sample_span_seconds=round(duration,6),launch_utc=event['utc'],scheduled_seconds=6,warmup_after_stage_seconds=1,scope_check='record starts one second after the selected Running line and samples for six seconds; completion event includes symbolization and may appear after next stage',perf_default_clock='kernel local_clock; do not directly subtract Python CLOCK_MONOTONIC without calibration')
  (directory/'capture-window.json').write_text(json.dumps(window,indent=2))
  stages.append(dict(stage=directory.name,samples=v['samples'],lost_samples=0,generated_code_samples=v['native_samples'],generated_code_percent=round(100*v['native_samples']/v['samples'],3),self_cpu_percent=selected,stats=table,top_symbols=counts.most_common(30),native_classification='sampled IPs inside anonymous RX mappings still present at post-sample snapshot; a conservative count when code retired earlier',perf_sha256=hashlib.sha256((directory/'perf.data').read_bytes()).hexdigest(),perf_bytes=(directory/'perf.data').stat().st_size,**window))
 (out/'hotspots.json').write_text(json.dumps(dict(version=version,summary=summary,stages=sorted(stages,key=lambda v:v['stage'])),indent=2)+'\n')
 print(version,'complete',len(stages),'windows',sum(s['samples'] for s in stages),'samples')
