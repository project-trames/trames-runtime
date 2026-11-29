from pathlib import Path
import subprocess,json,time,hashlib
r=Path(__file__).resolve().parent
ssh=['ssh','-F','/Users/main/dev/trames/target/local-ci/lima/linux/ssh.config','lima-linux']
exe='/mnt/trames-output/affine-loop-linux-target/release/examples/host-cost'
records=[]
for cycle,order in enumerate([['native','jit'],['jit','native']]*4):
 for position,lane in enumerate(order):
  start=time.time_ns()
  output=subprocess.check_output(ssh+['taskset -c 2 '+exe+' '+lane],text=True)
  rows=[json.loads(x) for x in output.splitlines()]
  assert len(rows)==(4 if lane=='native' else 16)
  records.append({'cycle':cycle,'position':position,'backend':lane,'start_unix_ns':start,'end_unix_ns':time.time_ns(),'rows':rows})
  (r/'micro-progress.json').write_text(json.dumps({'completed':len(records),'total':16,'last':lane}))
  print('completed',len(records),'of 16',lane,flush=True)
(r/'micro.json').write_text(json.dumps({'binary_sha256':hashlib.sha256((r.parent/'affine-loop-linux-target/release/examples/host-cost').read_bytes()).hexdigest(),'cycles':8,'samples_per_cell':5,'warmup_ms':250,'virtual_cpu':2,'records':records},indent=2)+'\n')
