#!/usr/bin/env python3
import collections,json,pathlib,re,subprocess,sys
out=pathlib.Path(sys.argv[1])
for directory in sorted(out.glob('*')):
 if not directory.is_dir() or not (directory/'perf.data').exists() or not (directory/'samples.txt').exists():continue
 if (directory/'analysis.json').exists():continue
 for name,args in [('flat.txt',['--no-children','-g','none','--percent-limit','0.2','--sort','symbol,dso']),('callers.txt',['--children','-g','graph,0.5,caller','--percent-limit','0.5','--sort','symbol,dso'])]:
  with (directory/name).open('w') as file:subprocess.run(['sudo','-n','perf','report','-i',str(directory/'perf.data'),'--stdio','--show-nr-samples']+args,stdout=file,stderr=subprocess.STDOUT,check=True)
 rows=[];names=collections.Counter();ips=collections.Counter();dsos=collections.Counter();cpus=collections.Counter()
 for line in (directory/'samples.txt').read_text().splitlines():
  m=re.match(r'(\d+)/(\d+)\s+(\S+):\s+([0-9a-f]+)\s+(.*?)\s+\(([^()]*)\)\s*$',line)
  if m:
   pid,tid,stamp,ip,symbol,dso=m.groups();names[symbol]+=1;ips[ip]+=1;dsos[dso]+=1;cpus[tid]+=1
 for line in (directory/'threads.jsonl').read_text().splitlines():rows.append(json.loads(line))
 states=collections.Counter();waiting=collections.Counter();workers=collections.defaultdict(collections.Counter)
 for row in rows:
  for thread in row['threads']:
   if 'cpu' in thread['name']:
    states[thread['state']]+=1;waiting[thread['wchan']]+=1;workers[thread['tid']][thread['state']]+=1
 native_path=directory/'native-code-corrected.json'
 if not native_path.exists():native_path=directory/'native-code.json'
 native=json.loads(native_path.read_text()) if native_path.exists() else {}
 result=dict(stage=directory.name,samples=sum(names.values()),top_symbols=names.most_common(30),top_dsos=dsos.most_common(10),sampled_threads=cpus.most_common(),top_ips=ips.most_common(20),cpu_thread_states=dict(states),cpu_thread_waits=dict(waiting),workers={str(k):dict(v) for k,v in workers.items()},native_samples=sum(x['count'] for x in native.get('sampled_ips',[])))
 (directory/'analysis.json').write_text(json.dumps(result,indent=2))
 print(json.dumps(result),flush=True)
