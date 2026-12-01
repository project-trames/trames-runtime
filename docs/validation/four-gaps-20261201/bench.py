from pathlib import Path
import subprocess,os,shlex,json,time,hashlib,shutil
r=Path('/Users/main/dev/trames');io=r/'target/local-ci/io';out=io/'four-gaps-20261201';out.mkdir(exist_ok=True);art=out/'bin';art.mkdir(exist_ok=True)
ssh=['ssh','-F',str(r/'target/local-ci/lima/linux/ssh.config'),'lima-linux']
for host,mem,route in [('apple',r/'runtime/target/release/examples/memory-ownership-bench',r/'runtime/benchmarks/native-route/target/release/trames-native-route-bench'),('linux',io/'phase4-linux-target/release/examples/memory-ownership-bench',io/'phase4-linux-target/release/trames-native-route-bench')]:
 for name,p in [('memory',mem),('route',route)]:shutil.copy2(p,art/(host+'-'+name))
manifest={p.name:dict(bytes=p.stat().st_size,sha256=hashlib.sha256(p.read_bytes()).hexdigest()) for p in art.iterdir()};(out/'artifacts.json').write_text(json.dumps(manifest,indent=2)+'\n')
source={str(p.relative_to(r/'runtime')):hashlib.sha256(p.read_bytes()).hexdigest() for p in (r/'runtime').rglob('*.rs') if 'target' not in p.parts and '.git' not in p.parts};(out/'source.json').write_text(json.dumps(source,indent=2)+'\n')
records=[]
for host in ['apple','linux']:
 for cycle in range(4):
  for case in ['b3','b4']:
   for raw in ([False,True] if cycle%2==0 else [True,False]):
    name=f'{host}-{case}-{int(raw)}-{cycle}';args=['python3',str(io/'vfs-wait4.py')]+(['taskset','-c','0-3'] if host=='linux' else [])+[str(art/(host+'-memory')),('raw-' if raw else '')+case]
    if host=='linux':args=ssh+['TMPDIR=/tmp '+' '.join(shlex.quote(x.replace(str(io),'/mnt/trames-output')) for x in args)]
    with (out/(name+'.log')).open('wb') as f:res=subprocess.run(args,stdout=f,stderr=subprocess.STDOUT,env=dict(os.environ,TMPDIR='/private/tmp'))
    row=dict(name=name,host=host,cycle=cycle,case=case,raw=raw,exit=res.returncode);records.append(row);print(row,flush=True);assert res.returncode==0
  name=f'{host}-route-{cycle}';args=['python3',str(io/'vfs-wait4.py')]+(['taskset','-c','2'] if host=='linux' else [])+[str(art/(host+'-route'))]
  if host=='linux':args=ssh+['TMPDIR=/tmp TRAMES_JIT_STATS=0 '+' '.join(shlex.quote(x.replace(str(io),'/mnt/trames-output')) for x in args)]
  with (out/(name+'.log')).open('wb') as f:res=subprocess.run(args,stdout=f,stderr=subprocess.STDOUT,env=dict(os.environ,TMPDIR='/private/tmp',TRAMES_JIT_STATS='0'))
  row=dict(name=name,host=host,cycle=cycle,case='route',exit=res.returncode);records.append(row);print(row,flush=True);assert res.returncode==0
  (out/'runs.json').write_text(json.dumps(records,indent=2)+'\n')
