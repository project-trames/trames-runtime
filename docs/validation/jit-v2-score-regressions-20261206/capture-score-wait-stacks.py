#!/usr/bin/env python3
import datetime,json,pathlib,subprocess,sys,time
out=pathlib.Path(sys.argv[1]);pid=int((out/'pid').read_text());seen=set()
while True:
 rows=[json.loads(l) for l in (out/'events.jsonl').read_text().splitlines()]
 for row in rows:
  if row['kind']!='profile_started' or row['workload'] not in ['Background Blur','Photo Filter','HDR']:continue
  name=row['workload']
  if name in seen:continue
  at=datetime.datetime.fromisoformat(row['utc']).timestamp()+6.4
  now=time.time()
  if now<at:continue
  seen.add(name)
  phase=next((r for r in reversed(rows) if r['kind']=='stage'),None)
  if now-at>1.0 or not phase or phase['workload']!=name:continue
  d=pathlib.Path(row['directory']);began=time.monotonic()
  with (d/'wait-stacks.txt').open('w') as file:
   result=subprocess.run(['sudo','-n','gdb','--batch','-nx','-iex','set auto-load safe-path /nonexistent','-ex','set pagination off','-ex','set print frame-arguments none','-ex','thread apply all bt 14','-ex','detach','-p',str(pid)],stdout=file,stderr=subprocess.STDOUT,timeout=20)
  print(json.dumps(dict(workload=name,duration=time.monotonic()-began,exit=result.returncode,after_cpu_sample=True)),flush=True)
 if len(seen)==3 or (out/'summary.json').exists():break
 time.sleep(0.05)
