from pathlib import Path
import subprocess,json,time,hashlib
r=Path(__file__).resolve().parent
ssh=['ssh','-F','/Users/main/dev/trames/target/local-ci/lima/linux/ssh.config','lima-linux']
old='/mnt/trames-output/host-cost-20261129'
base='/mnt/trames-output/affine-loop-20261129'
new='/mnt/trames-output/packed-code-20261129'
fixture=old+'/fixture.tar.gz e3e403c21642bfa76d9ab746e6e729f3b9c80c332168ea12367f37b83d69db91'
lanes=[('native-before','python3 '+old+'/native-gzip.py'),('baseline','taskset -c 2 '+base+'/host-app-jit '+fixture),('candidate','taskset -c 2 '+new+'/host-app-jit '+fixture),('rx-alias','taskset -c 2 /mnt/trames-output/rx-alias-20261129/host-app-jit '+fixture),('baseline-repeat','taskset -c 2 '+base+'/host-app-jit '+fixture),('candidate-repeat','taskset -c 2 '+new+'/host-app-jit '+fixture),('native-after','python3 '+old+'/native-gzip.py')]
for label,cmd in lanes:
 out=subprocess.run(ssh+[cmd],text=True,capture_output=True,timeout=600)
 (r/('final-gzip-'+label+'.json')).write_text(out.stdout);(r/('final-gzip-'+label+'.log')).write_text(out.stderr)
 assert out.returncode==0,(label,out.stdout,out.stderr)
 print('completed',label,flush=True)
