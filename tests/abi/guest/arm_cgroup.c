// SPDX-License-Identifier: GPL-3.0-or-later
#include "arm_probe.h"
#define cwd -100
#define openat(d,p,f) call(56,d,p,f)
#define open(p,f) openat(cwd,p,f)
#define mk(p) call(34,cwd,p,0755)
#define rm(p) call(35,cwd,p,512)
#define mount(t,f,data) six(40,"cgroup2",t,"cgroup2",f,data,0)
#define um(t) call(39,t,0,0)
#define fork() six(220,17,0,0,0,0,0)
#define move(p) put(p "/cgroup.procs","0\n",2)
#define enable(p) put(p "/cgroup.subtree_control","+pids",5)
#define disable(p) put(p "/cgroup.subtree_control","-pids",5)
static char buf[2048];
static word fs[16];
static int equal(const char *s,long n){
    if(n<0)return 0;
    for(long i=0;i<n;i++)if(!s[i]||s[i]!=buf[i])return 0;
    return !s[n];
}
static int get(const char *p,const char *s){
    long fd=open(p,0);
    if(fd<0)return 0;
    long n=call(63,fd,buf,sizeof(buf));
    return !call(57,fd,0,0)&&equal(s,n);
}
static long put(const char *p,const char *s,long n){
    long fd=open(p,1|512);
    if(fd<0)return fd;
    long r=call(64,fd,s,n);
    call(57,fd,0,0);
    return r;
}
// Native comparisons only mount read-only views in a private namespace.
static int views(void){
    check(!mount("a",15,0));
    check(!call(43,"a",fs,0)&&fs[0]==0x63677270&&(fs[10]&15)==15);
    long d=open("a",0);
    check(d>=0&&call(61,d,buf,sizeof(buf))>0);
    closefd(d);
    long c=open("a/cgroup.controllers",0);
    check(c>=0&&call(63,c,buf,sizeof(buf))>=0);
    closefd(c);
    check(!um("a"));
    return 0;
}
static int newapi(void){
    long c=call(430,"cgroup2",1,0);
    check(c>=0);
    check(six(431,c,0,"invalid",0,0,0)==-22);
    check(!six(431,c,6,0,0,0,0));
    long d=call(432,c,1,15);
    check(d>=0&&!six(429,d,"",cwd,"a",4,0));
    check(!call(44,d,fs,0)&&fs[0]==0x63677270);
    closefd(c);closefd(d);
    check(!um("a"));
    return 0;
}
static int hierarchy(void){
    char group[]="a/g000";
    for(int i=0;i<300;i++){
        group[3]='0'+i/100;
        group[4]='0'+i/10%10;
        group[5]='0'+i%10;
        check(!mk(group));
    }
    char path[160]="a/g299";
    for(int depth=0;depth<64;depth++){
        path[6+2*depth]='/';
        path[7+2*depth]='x';
        check(!mk(path));
    }
    long fd=open(path,0x10000);
    check(fd>=0);
    long procs=openat(fd,"cgroup.procs",0);
    check(procs>=0 && call(63,procs,buf,sizeof(buf))==0);
    closefd(procs);
    closefd(fd);
    for(int depth=64;depth>0;depth--){
        check(!rm(path));
        path[6+2*(depth-1)]=0;
    }
    check(!rm(path) && !mk(path));
    return 0;
}
static int lifecycle(void){
    check(get("/proc/self/cgroup","0::/\n"));
    check(get("a/cgroup.procs","1\n")&&get("a/cgroup.threads","1\n"));
    check(!mk("a/x")&&!mk("a/x/y"));
    check(get("a/x/cgroup.events","populated 0\nfrozen 0\n"));
    check(move("a/x/y")==2&&get("a/cgroup.procs",""));
    check(get("a/x/y/cgroup.procs","1\n")&&get("a/x/cgroup.events","populated 1\nfrozen 0\n"));
    check(get("/proc/self/cgroup","0::/x/y\n")&&get("/proc/1/cgroup","0::/x/y\n"));
    check(rm("a/x")==-16&&rm("a/x/y")==-16);
    check(move("a")==2&&!rm("a/x/y")&&!rm("a/x"));
    return 0;
}
static int inherited(void){
    check(!mk("a/x")&&move("a/x")==2);
    long inherited_fd=open("/proc/self/cgroup",0);
    check(inherited_fd>=0);
    long child=fork();
    if(!child){
        check(get("/proc/self/cgroup","0::/x\n")&&move("a")==2);
        check(call(63,inherited_fd,buf,32)==6&&equal("0::/x\n",6));
        check(get("/proc/1/cgroup","0::/x\n")&&get("/proc/self/cgroup","0::/\n"));
        return 0;
    }
    check(reap(child)&&get("a/x/cgroup.procs","1\n")&&get("a/cgroup.procs",""));
    return 0;
}
static int limits(void){
    check(enable("a")==5&&!mk("a/x")&&enable("a/x")==5&&!mk("a/x/y"));
    check(move("a/x")==-16&&move("a/x/y")==2);
    check(disable("a")==-16&&enable("a/x/y")==-16);
    check(put("a/x/pids.max","1",1)==1&&fork()==-11);
    check(get("a/x/pids.events.local","max 1\n")&&get("a/x/y/pids.events","max 0\n"));
    check(get("a/x/pids.current","1\n")&&get("a/x/y/pids.current","1\n"));
    check(put("a/x/pids.max","0x2\n",4)==4);
    long child=fork();
    if(!child)return !get("a/x/pids.current","2\n");
    check(reap(child)&&get("a/x/pids.current","1\n")&&get("a/x/pids.peak","2\n"));
    check(put("a/x/y/pids.max","0",1)==1&&fork()==-11);
    check(get("a/x/pids.events","max 2\n")&&get("a/x/y/pids.events","max 1\n"));
    return 0;
}
static int generation(void){
    check(enable("a")==5&&!mk("a/x"));
    long fd=open("a/x/pids.max",2);
    word stat[16];
    check(fd==3&&!call(80,fd,stat,0));
    word original=stat[1];
    check(fd>=0&&disable("a")==5&&open("a/x/pids.max",0)==-2&&enable("a")==5);
    check(!call(80,fd,stat,0)&&stat[1]==original);
    check(open("/proc/self/fd/3",1)==-19);
    check(call(64,fd,"1",1)==-19&&get("a/x/pids.max","max\n"));
    closefd(fd);
    fd=open("a/x/cgroup.procs",2);
    check(fd>=0&&!rm("a/x")&&!mk("a/x"));
    check(call(64,fd,"0",1)==-19&&get("a/x/cgroup.procs",""));
    closefd(fd);
    for(int i=0;i<144;i++)check(!rm("a/x")&&!mk("a/x"));
    return 0;
}
static int views2(void){
    check(!mk("a/x")&&!mount("b",15,0));
    check(move("b/x")==-30&&move("a/x")==2&&get("b/x/cgroup.procs","1\n"));
    check(!um("a")&&!um("b")&&!mount("a",14,0));
    check(get("a/x/cgroup.procs","1\n"));
    check(!six(40,"a/x","b",0,4096,0,0)&&get("b/cgroup.procs","1\n"));
    check(!mk("b/y")&&!call(49,"b/y",0,0));
    check(call(17,buf,64,0)==5&&equal("/b/y",4));
    check(!call(49,"../..",0,0)&&!um("b"));
    return 0;
}
static int into(void){
    check(!mk("a/x")&&enable("a")==5);
    long d=open("a/x",0x200000);
    word args[11]={[0]=1UL<<33,[4]=17,[10]=d};
    check(d>=0&&put("a/x/pids.max","0",1)==1&&call(435,args,sizeof(args),0)==-11);
    check(put("a/x/pids.max","max",3)==3);
    long child=call(435,args,sizeof(args),0);
    if(!child)return !get("/proc/self/cgroup","0::/x\n");
    check(reap(child)&&get("a/x/pids.current","0\n")&&get("a/x/pids.peak","1\n"));
    check(!rm("a/x")&&call(435,args,sizeof(args),0)==-19);
    closefd(d);
    return 0;
}
static int launch_policy(void){
    word a[4]={2},ignore[4]={1},old[4]={0};
    word limits[2]={8192,16384},prev[2],next[2]={4096,4096};
    check(!four(134,10,a,0,8)&&!four(134,12,ignore,0,8));
    for(int i=4;i<=8;i+=4){
        word initial[2];
        check(!call(163,i,initial,0));
        if(i==4)check(initial[0]==0&&initial[1]==~0UL);
        check(!four(261,0,i,limits,prev)&&prev[0]==initial[0]&&prev[1]==initial[1]);
        check(!call(163,i,prev,0)&&prev[0]==8192&&prev[1]==16384);
    }
    word args[11]={[0]=(1UL<<33)|(1UL<<32),[4]=17};
    check(!mk("a/x"));
    long d=open("a/x",0x200000);
    check(d>=0);
    args[10]=d;
    long child=call(435,args,sizeof(args),0);
    if(!child){
        check(get("/proc/self/cgroup","0::/x\n"));
        check(!four(134,10,0,old,8)&&!old[0]);
        check(!four(134,12,0,old,8)&&old[0]==1);
        check(!call(163,8,prev,0)&&prev[0]==8192);
        check(!call(164,8,next,0));
        return 0;
    }
    check(reap(child)&&!four(134,10,0,old,8)&&old[0]==2);
    check(!call(163,8,prev,0)&&prev[0]==8192);
    closefd(d);
    return 0;
}
static int threads(void){
    static char stack[32768] __attribute__((aligned(16)));
    check(!mk("a/x")&&enable("a")==5&&move("a/x")==2);
    check(put("a/x/pids.max","1",1)==1);
    check(call(220,0x10f00,stack+sizeof(stack),0)==-11);
    check(put("a/x/pids.max","2",1)==1);
    int gate[2];
    check(!call(59,gate,0,0));
    static int reader;
    reader=gate[0];
    long tid=call(220,0x10f00,stack+sizeof(stack),0);
    if(!tid){
        char x;
        call(63,reader,&x,1);
        call(93,0,0,0);
        __builtin_unreachable();
    }
    check(tid>1&&get("a/x/pids.current","2\n")&&get("a/x/cgroup.procs","1\n"));
    check(move("a")==2&&get("a/x/pids.current","0\n")&&get("a/x/cgroup.threads",""));
    check(move("a/x")==2&&call(64,gate[1],"x",1)==1);
    for(int i=0;i<20;i++){
        if(get("a/x/pids.current","1\n"))return 0;
        check(!later());
    }
    return 201;
}
static int io(void){
    check(!mk("a/x"));
    long fd=open("a/cgroup.subtree_control",2);
    struct vector v[2]={{"+pi",3},{"ds\n",3}};
    check(fd>=0&&call(66,fd,v,2)==6);
    check(four(67,fd,buf,3,0)==3&&equal("pid",3));
    check(!call(62,fd,0,0)&&call(63,fd,buf,5)==5&&equal("pids\n",5));
    closefd(fd);
    check(put("a/x/pids.max","-1",2)==-22&&get("a/x/pids.max","max\n"));
    check(put("a/x/cgroup.procs","9999",4)==-3&&put("a/x/cgroup.procs","bad",3)==-22);
    check(put("a/cgroup.subtree_control","-pids +unknown",14)==-22&&get("a/x/pids.max","max\n"));
    check(open("a/x/not-a-file",65)==-1&&call(35,cwd,"a/x/cgroup.procs",0)==-1);
    check(later()==0);
    return 0;
}
int main(int argc,char **argv){
    if(argc!=2)return 253;
    char test=argv[1][0];
    if(test=='r')return !(get("/proc/self/cgroup","0::/x\n")&&call(25,3,1,0)==-9);
    if(test=='v')return views();
    if(test=='n')return newapi();
    check(!mount("a",14,"nsdelegate,memory_recursiveprot"));
    if(test=='e'){
        check(!mk("a/x")&&move("a/x")==2);
        char *cmd[]={"/bin/probe","r",0};
        check(open("/bin/probe",0x200000|CE)==3);
        check(call(221,"/proc/self/fd/9",cmd,0)==-2);
        call(221,"/proc/self/fd/3",cmd,0);
        return 251;
    }
    switch(test){
        case 'h':return hierarchy();
        case 'l':return lifecycle();
        case 'i':return inherited();
        case 'p':return limits();
        case 'g':return generation();
        case 'a':return views2();
        case 'c':return into();
        case 'w':return io();
        case 's':return launch_policy();
        case 't':return threads();
    }
    return 252;
}
