from pathlib import Path
import subprocess,re,os
r=Path('/Users/main/dev/trames');ssh=['ssh','-F',str(r/'target/local-ci/lima/linux/ssh.config'),'lima-linux']
for host in ['apple','linux']:
 s=Path('/private/tmp/four-gaps-final2-'+host+'.log').read_text()
 for crate,args,suffix in [('trames_vulkan',['--ignored','--skip','costs','--skip','manual','--test-threads=1'],'driver'),('trames_memory',['layout','--nocapture','--test-threads=1'],'layout')]:
  p=re.findall(r'Running unittests src/lib.rs \(([^)]+/'+crate+'-[^)]+)\)',s)[0]
  if host=='apple': p=str(r/'runtime'/p)
  cmd=[p,*args] if host=='apple' else ssh+[' '.join([p,*args])]
  with Path('/private/tmp/four-gaps-final-'+host+'-'+suffix+'.log').open('w') as f:res=subprocess.run(cmd,stdout=f,stderr=subprocess.STDOUT,env=dict(os.environ,MVK_CONFIG_LOG_LEVEL='0'))
  print(host,suffix,res.returncode,flush=True);assert res.returncode==0
