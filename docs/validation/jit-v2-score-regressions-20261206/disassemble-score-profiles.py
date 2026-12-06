#!/usr/bin/env python3
import pathlib,subprocess,json,sys
out=pathlib.Path(sys.argv[1])
for d in out.iterdir():
 if not d.is_dir() or not (d/'perf.data').exists():continue
 path=d/'native-code-corrected.json'
 if not path.exists():path=d/'native-code.json'
 if not path.exists():continue
 v=json.loads(path.read_text());rows=v['sampled_ips'][:8]
 with (d/'hot-native-asm.txt').open('w') as f:
  for row in rows:
   ip=row['ip'];page=ip&~4095;path=d/f'code-{page:x}.bin'
   if not path.exists():continue
   f.write(f'\nSAMPLED_IP {ip:x} COUNT {row["count"]}\n');f.flush()
   subprocess.run(['aarch64-linux-gnu-objdump','-D','-b','binary','-m','aarch64',f'--adjust-vma={page}',f'--start-address={max(page,ip-24)}',f'--stop-address={min(page+4096,ip+40)}',str(path)],stdout=f,check=True)
 print(d.name,'native disassembly saved')
