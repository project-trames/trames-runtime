#!/usr/bin/env python3
import collections,json,pathlib,re,sys,time
out=pathlib.Path(sys.argv[1]);pid=int((out/'pid').read_text());seen=set()
while True:
 for file in out.glob('*/native-code.json'):
  if str(file) in seen:continue
  directory=file.parent;maps=pathlib.Path(f'/proc/{pid}/maps').read_text();(directory/'maps-at-native-capture.txt').write_text(maps);regions=[]
  for line in maps.splitlines():
   p=line.split();a,b=(int(x,16) for x in p[0].split('-'))
   if 'r' in p[1] and 'x' in p[1] and len(p)==5:regions.append((a,b))
  ips=collections.Counter()
  for line in (directory/'samples.txt').read_text().splitlines():
   m=re.match(r'\S+\s+\S+:\s+([0-9a-f]+)\s+',line)
   if m:
    ip=int(m[1],16)
    if any(a<=ip<b for a,b in regions):ips[ip]+=1
  pages=set()
  for ip,count in ips.most_common(256):
   for page in [(ip&~4095)-4096,ip&~4095,(ip&~4095)+4096]:
    if any(a<=page and page+4096<=b for a,b in regions):pages.add(page)
  rows=[]
  with open(f'/proc/{pid}/mem','rb',buffering=0) as memory:
   for page in sorted(pages):
    try:memory.seek(page);raw=memory.read(4096)
    except OSError:continue
    name=f'code-{page:x}.bin';(directory/name).write_bytes(raw);rows.append(dict(base=page,path=name,size=len(raw)))
  (directory/'native-code-corrected.json').write_text(json.dumps(dict(sampled_ips=[dict(ip=ip,count=count) for ip,count in ips.most_common()],pages=rows),indent=2))
  print(json.dumps(dict(workload=directory.name,native_samples=sum(ips.values()),sampled_ips=len(ips),pages=len(rows))),flush=True);seen.add(str(file))
 if len(seen)==7 or (out/'summary.json').exists():break
 time.sleep(0.2)
