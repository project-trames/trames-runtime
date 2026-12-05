from pathlib import Path
import subprocess,json,hashlib
r=Path(__file__).resolve().parent;n=r/'native-files';data=(n/'busybox').read_bytes();result=[]
for copies in [1,4]:
 inp=n/('input-'+str(copies));out=n/'out.gz';inp.write_bytes(data*copies);samples=[]
 for sample in range(4):
  value=json.loads(subprocess.check_output(['taskset','-c','2',str(r/'host-cost-timer'),str(out),str(n/'ld.so'),str(n/'busybox'),'gzip','-n','-c',str(inp)],text=True))
  assert value['wait_status']==0;samples.append(value['elapsed_ns'])
 result.append({'copies':copies,'input_bytes':inp.stat().st_size,'input_sha256':hashlib.sha256(inp.read_bytes()).hexdigest(),'output_bytes':out.stat().st_size,'output_sha256':hashlib.sha256(out.read_bytes()).hexdigest(),'samples_ns':samples})
print(json.dumps(result,indent=2))
