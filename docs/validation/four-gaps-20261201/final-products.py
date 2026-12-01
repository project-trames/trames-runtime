from pathlib import Path
import os,subprocess
r=Path('/Users/main/dev/trames');io=r/'target/local-ci/io'
env=dict(os.environ,DEVELOPER_DIR='/Applications/Xcode.app/Contents/Developer',CARGO_PROFILE_RELEASE_OVERFLOW_CHECKS='false',TRAMES_MOLTENVK_STATIC_DIR=str(r/'target/moltenvk-patched/macos-arm64-3f21a4fe5f53005ad543'))
for name,cwd,extra,package in [('ffi',r,{},'trames-ffi'),('mac',io/'thunk-p2-mac-source',{'CARGO_TARGET_DIR':'/Users/main/dev/trames-mac/target'},'trames-mac')]:
 with Path('/private/tmp/four-gaps-final-'+name+'-check.log').open('w') as out:
  result=subprocess.run(['cargo','check','--release','--locked','--offline','-p',package],cwd=cwd,env=dict(env,**extra),stdout=out,stderr=subprocess.STDOUT)
 print(name,result.returncode,flush=True);assert result.returncode==0
subprocess.check_call(['rsync','-a','--delete','--exclude=.git','--exclude=target',str(r/'runtime')+'/',str(io/'android-workspace-runtime')+'/'])
ssh=['ssh','-F',str(r/'target/local-ci/lima/linux/ssh.config'),'lima-linux']
for name,source,target,package,features in [('linux','phase4-linux-product','phase4-linux-product-target','trames-linux-app',[]),('android','android-workspace-source','interpreter-p1-product-target','trames-android-core',['--features','jit'])]:
 cmd='export PATH=/home/main.guest/.cargo/bin:$PATH TMPDIR=/mnt/trames-output/phase4-tmp CARGO_BUILD_JOBS=3 CARGO_INCREMENTAL=0 CARGO_PROFILE_RELEASE_OVERFLOW_CHECKS=false CARGO_TARGET_DIR=/mnt/trames-output/'+target+'; cd /mnt/trames-output/'+source+'; cargo check --release --locked --offline -p '+package+' '+' '.join(features)
 with Path('/private/tmp/four-gaps-final-'+name+'-check.log').open('w') as out:result=subprocess.run(ssh+[cmd],stdout=out,stderr=subprocess.STDOUT)
 print(name,result.returncode,flush=True);assert result.returncode==0
