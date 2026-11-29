from pathlib import Path
import hashlib,json,os,platform,subprocess
root=Path(__file__).resolve().parent
paths={k:root/('memory-blocks-'+k) for k in ['baseline','candidate']}
records=[]
for pair in range(8):
 order=['baseline','candidate'] if pair%2==0 else ['candidate','baseline']
 for position,lane in enumerate(order):
  out=subprocess.check_output(['taskset','-c','2',str(paths[lane])],text=True)
  rows=[json.loads(line) for line in out.splitlines()]
  assert {r['mode'] for r in rows}=={'serial','guarded','private','readonly'}
  for row in rows:assert row['memory']==1572864 and row['fallback']==0
  records.append({'pair':pair,'position':position,'lane':lane,'rows':rows})
print(json.dumps({'kernel':platform.release(),'machine':platform.machine(),'page_size':os.sysconf('SC_PAGE_SIZE'),'pinned_cpu':2,'sha256':{k:hashlib.sha256(p.read_bytes()).hexdigest() for k,p in paths.items()},'records':records},indent=2))
