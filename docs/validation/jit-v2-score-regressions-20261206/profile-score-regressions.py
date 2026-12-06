#!/usr/bin/env python3
"""Sample only the seven score regressions, using the exact ordinary binary."""
import collections, datetime, json, os, pathlib, re, subprocess, sys, time
OUT = pathlib.Path(sys.argv[1]); OUT.mkdir(parents=True, exist_ok=True)
BINARY = sys.argv[2]
TARGETS = {('Multi-Core','File Compression'),('Multi-Core','Photo Library'),('Multi-Core','Asset Compression'),('Single-Core','Object Detection'),('Multi-Core','Background Blur'),('Multi-Core','HDR'),('Multi-Core','Photo Filter')}
LOG = OUT/'console.log'
env = dict(os.environ, TRAMES_GEEKBENCH_KEEP='1')
log = LOG.open('wb',buffering=0)
proc = subprocess.Popen([BINARY,'/mnt/trames-source/target/jit-v2-geekbench/geekbench-debian.tar.gz','11fbb669976a5c86d88b67647fa66831996b5ee316a95ae2a1b33fc57545ea07','14400'],stdout=log,stderr=subprocess.STDOUT,env=env)
(OUT/'pid').write_text(str(proc.pid))
events=(OUT/'events.jsonl').open('w',buffering=1)
mode=None; phase=None; seen=set(); pending=None; active=None; offset=0; fragment=b''; began=time.monotonic(); next_threads=0

def event(kind,**kwargs):
    row=dict(kind=kind,elapsed=round(time.monotonic()-began,6),utc=datetime.datetime.now(datetime.timezone.utc).isoformat(),**kwargs)
    events.write(json.dumps(row)+'\n'); print(json.dumps(row),flush=True)

def threads():
    result=[]
    for p in pathlib.Path(f'/proc/{proc.pid}/task').glob('*'):
        try:
            raw=(p/'stat').read_text(); fields=raw[raw.rfind(')')+2:].split()
            result.append(dict(tid=int(p.name),name=(p/'comm').read_text().strip(),state=fields[0],utime=int(fields[11]),stime=int(fields[12]),minor_faults=int(fields[7]),major_faults=int(fields[9]),wchan=(p/'wchan').read_text().strip()))
        except (FileNotFoundError,PermissionError,ProcessLookupError): pass
    return result

def finish_profile():
    global active
    slot=active; slot['record'].wait(); slot['stat'].wait(); slot['threads'].close(); slot['err'].close()
    directory=slot['directory']
    with (directory/'samples.txt').open('w') as f:
        subprocess.run(['sudo','-n','perf','script','-i',str(directory/'perf.data'),'-G','-F','pid,tid,time,ip,sym,dso'],stdout=f,stderr=subprocess.DEVNULL,check=True)
    # Save only sampled anonymous RX pages while their native generation lives.
    helper=r'''
import collections,json,pathlib,re,sys
pid=int(sys.argv[1]);out=pathlib.Path(sys.argv[2]);maps=pathlib.Path(f'/proc/{pid}/maps').read_text();(out/'maps-after.txt').write_text(maps)
regions=[]
for line in maps.splitlines():
 p=line.split();start,end=(int(x,16) for x in p[0].split('-'))
 if 'r' in p[1] and 'x' in p[1] and len(p)==5:regions.append((start,end))
ips=collections.Counter()
for line in (out/'samples.txt').read_text().splitlines():
 parts=line.split()
 if len(parts)<4:continue
 try:ip=int(parts[2],16)
 except ValueError:continue
 if any(a<=ip<b for a,b in regions):ips[ip]+=1
pages=set()
for ip,count in ips.most_common(256):
 for page in [(ip&~4095)-4096,ip&~4095,(ip&~4095)+4096]:
  if any(a<=page and page+4096<=b for a,b in regions):pages.add(page)
rows=[]
with open(f'/proc/{pid}/mem','rb',buffering=0) as mem:
 for page in sorted(pages):
  try:mem.seek(page);raw=mem.read(4096)
  except OSError:continue
  name=f'code-{page:x}.bin';(out/name).write_bytes(raw);rows.append(dict(base=page,path=name,size=len(raw)))
(out/'native-code.json').write_text(json.dumps(dict(sampled_ips=[dict(ip=ip,count=count) for ip,count in ips.most_common()],pages=rows),indent=2))
'''
    snap=subprocess.run(['sudo','-n','python3','-c',helper,str(proc.pid),str(directory)],capture_output=True,text=True)
    (directory/'snapshot-status.txt').write_text(snap.stderr)
    event('profile_done',mode=slot['mode'],workload=slot['workload'],directory=str(directory),bytes=(directory/'perf.data').stat().st_size,phase_still_matches=phase==(slot['mode'],slot['workload']),snapshot_exit=snap.returncode)
    active=None

event('started',pid=proc.pid,binary=BINARY)
while proc.poll() is None:
    with LOG.open('rb') as f:
        f.seek(offset);data=f.read();offset+=len(data)
    fragment+=data
    lines=fragment.split(b'\n');fragment=lines.pop()
    for raw in lines:
        line=raw.decode('utf-8','replace').strip()
        if line in ('Single-Core','Multi-Core'):
            mode=line;event('mode',mode=mode)
        elif line.startswith('Running '):
            name=line[8:].strip();phase=(mode,name);event('stage',mode=mode,workload=name)
            if phase in TARGETS and phase not in seen:
                pending=(time.monotonic()+1,mode,name);seen.add(phase)
    now=time.monotonic()
    if active and now>=next_threads:
        active['threads'].write(json.dumps(dict(elapsed=now-began,threads=threads()))+'\n');next_threads=now+0.5
    if active and active['record'].poll() is not None: finish_profile()
    if pending and not active and now>=pending[0]:
        _,m,n=pending;pending=None;directory=OUT/(m.lower()+'-'+n.lower().replace(' ','-'));directory.mkdir()
        (directory/'maps-before.txt').write_text(pathlib.Path(f'/proc/{proc.pid}/maps').read_text())
        err=(directory/'record.log').open('w')
        record=subprocess.Popen(['sudo','-n','perf','record','-q','-e','cpu-clock','-F','199','--call-graph','dwarf,8192','-p',str(proc.pid),'-o',str(directory/'perf.data'),'--','sleep','6'],stdout=err,stderr=err)
        stat=subprocess.Popen(['sudo','-n','perf','stat','-x',';','-e','task-clock,context-switches,cpu-migrations,page-faults','-p',str(proc.pid),'-o',str(directory/'stat.csv'),'--','sleep','6'],stdout=err,stderr=err)
        active=dict(record=record,stat=stat,directory=directory,threads=(directory/'threads.jsonl').open('w',buffering=1),err=err,mode=m,workload=n)
        next_threads=0;event('profile_started',mode=m,workload=n,directory=str(directory))
    time.sleep(0.1)
if active:finish_profile()
log.close()
text=LOG.read_text(errors='replace')
complete='\nLINUX_GEEKBENCH_DONE:0' in text
(OUT/'summary.json').write_text(json.dumps(dict(binary=BINARY,pid=proc.pid,exit=proc.returncode,completed=complete,targets=[list(x) for x in sorted(TARGETS)],observed=[list(x) for x in sorted(seen)]),indent=2))
event('finished',exit=proc.returncode,completed=complete,targets_seen=len(seen))
