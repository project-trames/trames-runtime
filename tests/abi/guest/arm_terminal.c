// SPDX-License-Identifier: GPL-3.0-or-later
// The private Guest boot namespace has no devpts until init mounts it.
#include "arm_probe.h"
int main(int argc,char **argv,char **envp){
    (void)later;
    (void)reap;
    check(argc>=2);
    check(!six(40,"devtmpfs","/dev","devtmpfs",2,"mode=755,size=4m",0));
    check(!call(34,-100,"/dev/pts",0755));
    check(!six(40,"devpts","/dev/pts","devpts",2,"newinstance,gid=5,mode=620,ptmxmode=666",0));
    call(221,argv[1],argv+1,envp);
    return 200;
}
