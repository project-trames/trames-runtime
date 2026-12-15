// SPDX-License-Identifier: GPL-3.0-or-later
#include "arm_probe.h"

extern int strcmp(const char *,const char *);
#define q(cmd,path,buf) four(60,cmd,path,77,buf)
#define byfd(fd,cmd,buf) four(443,fd,cmd,77,buf)
#define open(p) call(56,-100,p,0x200000)
#define quotaon 0x80000200UL
#define getfmt 0x80000400UL
#define getquota 0x80000700UL

static int paths(void){
    check(q(0x80000103,1,1)==-22 && q(0x800001ff,0,1)==-22);
    check(q(getfmt,0,1)==-19 && q(0,0,1)==-19);
    check(q(getfmt,1,1)==-14 && q(getfmt,"",1)==-2);
    check(q(getfmt,"sample",1)==-15 && q(getfmt,"sample/no",1)==-20);
    check(q(getquota,"/",1)==-15 && q(getquota,"/dev/null",1)==-15);
    check(q(0xdeadbe00,"no-device",1)==-2);
    check(q(0xdeadbe00,"sample",1)==-15);
    check(q(0x100000000UL+getfmt,"sample",1)==-15);
    static char big[4097];
    for(int i=0;i<4096;i++)big[i]='x';
    check(q(getquota,big,1)==-36);
    return 0;
}
static int files(void){
    check(q(quotaon,0,1)==-19);
    check(q(quotaon,"sample",1)==-15);
    check(q(quotaon,"not-here","sample")==-2);
    check(q(quotaon,"sample","no-file")==-15);
    check(q(quotaon,1,"sample")==-14);
    check(q(quotaon+3,1,"sample")==-22);
    return 0;
}
static int all(void){
    for(int i=0;i<3;i++){
        check(!q(0x80000100UL+i,0,1));
        check(q(0x580700+i,0,1)==-19);
        check(q(0x80000100UL+i,"sample",1)==-15);
    }
    return 0;
}
static int matrix(long fd,int ro){
    check(fd>=0);
    for(unsigned family=0;family<2;family++){
        for(unsigned op=0;op<=10;op++){
            unsigned cmd=((family?0x5800:0x800000)+op)<<8;
            int read=family?(op==3||op==5||(op>=7&&op<=9)):(op==1||op==4||op==5);
            for(unsigned kind=0;kind<4;kind++){
                long want=kind==3?-22:ro&&!read?-30:-38;
                check(byfd(fd,cmd|kind,1)==want);
            }
        }
    }
    check(byfd(fd|(1UL<<32),getfmt|(1UL<<32),1)==-38);
    check(byfd(fd,0xffffffff,1)==-22);
    return 0;
}
static int fds(void){
    check(byfd(-1,0xffffffff,1)==-9 && byfd(-100,getfmt,1)==-9);
    long fd=open("/proc/self");
    check(!matrix(fd,0));
    long other=call(23,fd,0,0);
    closefd(fd);
    check(byfd(fd,0xff,1)==-9 && byfd(other,getquota,1)==-38);
    closefd(other);
    int f[2];
    check(!call(59,f,0,0) && !matrix(f[0],0) && !matrix(f[1],0));
    check(!matrix(call(19,0,0,0),0));
    return 0;
}
static int mounts(void){
    check(!matrix(open("/sample"),1));
    check(!six(40,0,"/tmp","tmpfs",0,"size=32k",0));
    long fd=open("/tmp");
    check(!matrix(fd,0));
    check(!six(40,0,"/tmp",0,33,0,0));
    check(!matrix(fd,1));
    check(!call(39,"/tmp",2,0));
    check(!matrix(fd,1));
    closefd(fd);
    return 0;
}
static int seed(void){
    long fd=four(56,-100,"/tmp/paths",0xc2,0600);
    check(fd>=0);
    check(four(68,fd,"/sample",8,4093)==8);
    check(four(68,fd,"/tmp/quota",11,8192)==11);
    closefd(fd);
    check(!call(36,"/sample",-100,"/tmp/link"));
    return 0;
}
static int mapped(void){
    long fd=call(56,-100,"/tmp/paths",0);
    check(fd>=0 && !matrix(fd,0));
    long p=six(222,0,12288,1,2,fd,0);
    check(p>0);
    closefd(fd);
    check(q(quotaon+3,p+4093,p+8192)==-22);
    check(q(quotaon,p+4093,p+8192)==-15);
    check(q(getfmt,"/tmp/link",1)==-15);
    return 0;
}
int main(int argc,char **argv){
    check(argc==2);
    if(!strcmp(argv[1],"paths"))return paths();
    if(!strcmp(argv[1],"files"))return files();
    if(!strcmp(argv[1],"all"))return all();
    if(!strcmp(argv[1],"fds"))return fds();
    if(!strcmp(argv[1],"mounts"))return mounts();
    if(!strcmp(argv[1],"seed"))return seed();
    if(!strcmp(argv[1],"mapped"))return mapped();
    return 1;
}
