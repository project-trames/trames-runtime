from pathlib import Path
import os,subprocess
r=Path('/Users/main/dev/trames');env=dict(os.environ,DEVELOPER_DIR='/Applications/Xcode.app/Contents/Developer')
for target,sdk,native in [('aarch64-apple-ios','iphoneos','ios-arm64-e76afbff22908bad2eb9'),('aarch64-apple-ios-sim','iphonesimulator','ios-simulator-arm64-07142677f5ff2a2b77c4')]:
 sdkroot=subprocess.check_output(['xcrun','--sdk',sdk,'--show-sdk-path'],env=env,text=True).strip()
 with Path('/private/tmp/prctl-'+target+'.log').open('w') as log:res=subprocess.run(['cargo','check','--release','--locked','--offline','-p','trames-ffi','--target',target],cwd=r,env=dict(env,SDKROOT=sdkroot,TRAMES_MOLTENVK_STATIC_DIR=str(r/'target/moltenvk-patched'/native)),stdout=log,stderr=subprocess.STDOUT)
 print(target,res.returncode,flush=True);assert res.returncode==0
