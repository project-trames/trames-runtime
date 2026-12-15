// SPDX-License-Identifier: GPL-3.0-or-later
#include "arm_probe.h"
extern char *strstr(const char *,const char *);
extern int snprintf(char *,word,const char *,...);
extern int strcmp(const char *,const char *);
extern int memcmp(const void *,const void *,word);
#define pr(op,b,c) call(167,op,b,c)
#define fork() call(220,17,0,0)
#define AUXV 0x41555856
#define VMA 0x53564d41
#define label(start,len,s) six(167,VMA,0,start,len,s,0)
#define P 4096
static int thread(void){
    check(pr(0xabcdef00,0,0)==-22);
    check(pr(13,0,0)==0 && pr(14,1,0)==-22 && pr(14,0,0)==0);
    check(pr(31,0,0)==0 && pr(32,0,0)==0);
    long before=pr(30,0,0);
    check(!pr(29,125000,0) && pr((1UL<<32)|30,0,0)==125000);
    check(!pr(33,1,1) && pr(34,0,0)==1);
    check(pr(33,0,1)==-22 && pr(34,0,1)==-22 && four(167,33,1,0,1)==-22);
    word address=123;
    int cell=0;
    check(call(96,&cell,0,0)==call(178,0,0,0));
    check(!pr(40,&address,0) && address==(word)&cell && pr(40,1,0)==-14);
    long pid=fork();
    if(!pid){
        check(!pr(40,&address,0) && !address);
        check(pr(30,0,0)==125000 && !pr(29,19,0) && !pr(29,0,0) && pr(30,0,0)==125000);
        check(pr(34,0,0)==1 && !pr(33,1,0) && !pr(34,0,0));
        check(!pr(33,1,2) && pr(34,0,0)==2);
        return 0;
    }
    check(reap(pid) && pr(34,0,0)==1);
    check(!pr(33,0,0) && pr(34,0,0)==2);
    check(!pr(29,0,0) && pr(30,0,0)==before);
    check(!pr(29,0x100000001UL,0) && pr(30,0,0)==0x100000001L);
    check(pr(33,1,7)==-22 && pr(34,0,0)==1 && !pr(33,1,2));
    check(!pr(29,0,0));
    return 0;
}
static int policy(void){
    check(pr(52,0,0)>=0 && pr(52,1,0)==-19 && pr(52,1,1)==-22);
    check(pr(53,1,0)==-19 && pr(53,0,0)==-34 && four(167,53,0,2,1)==-22);
    check(!pr(41,0,0) && !pr(42,0,0));
    check(pr(41,0,2)==-22 && pr(41,1,1)==-22 && pr(42,1,0)==-22);
    check(!pr(41,1,2) && pr(42,0,0)==3);
    long can=pr(58,0,0);
    if(can>=0){
        check(pr(57,2,0)==-22 && pr(58,0,1)==-22);
        check(!pr(57,1,0) && pr(58,0,0)==1);
    }else check(can==-1 && pr(57,2,0)==-1);
    long pid=fork();
    if(!pid){
        check(pr(42,0,0)==3 && !pr(41,1,0) && pr(42,0,0)==1);
        if(can>=0) check(pr(58,0,0)==1 && !pr(57,0,0) && !pr(58,0,0));
        if(!call(174,0,0,0))check(!call(146,1001,0,0));
        check(pr(58,0,0)==-1 && pr(57,0,0)==-1);
        return 0;
    }
    check(reap(pid) && pr(42,0,0)==3);
    if(can>=0)check(pr(58,0,0)==1 && !pr(57,0,0));
    return 0;
}
static int sub(void){
    int n=-1;
    return pr(37,&n,0)?-1:n;
}
static char stack[32768] __attribute__((aligned(16)));
static int done,result;
extern long spawn(word,void *,word,word,int *);
asm(".global spawn\nspawn:\n mov x8,#220\n svc 0\n cbnz x0,1f\n b peer\n1: ret\n");
static int sharing(void){
    word ptr=0;
    check(!pr(40,&ptr,0) && ptr==(word)&done);
    check(sub()==1 && pr(42,0,0)==1 && pr(34,0,0)==1 && pr(30,0,0)==314159);
    check(!pr(36,0,0) && !pr(41,1,2) && !pr(33,1,0) && !pr(29,271828,0));
    return 0;
}
__attribute__((used,noreturn)) static void peer(void){
    result=sharing();
    call(93,0,0,0);
    __builtin_unreachable();
}
static int shared(void){
    check(!pr(36,1,0) && !pr(41,1,0) && !pr(33,1,1) && !pr(29,314159,0));
    done=1;
    check(spawn(0x210f00,stack+sizeof stack,0,0,&done)>0);
    while(__atomic_load_n(&done,__ATOMIC_ACQUIRE))check(!later());
    check(!result && sub()==0 && pr(42,0,0)==3 && pr(34,0,0)==1 && pr(30,0,0)==314159);
    long pid=call(220,0x4111,0,0);
    if(!pid){
        int failed=sub() || pr(42,0,0)!=3 || pr(41,0,0);
        call(93,failed,0,0);
        __builtin_unreachable();
    }
    check(reap(pid) && !pr(42,0,0));
    return 0;
}
static int adopt(int zombie,int ignore){
    // A second subreaper below the initial process must win.
    check(!pr(36,1,0) && sub()==1 && pr(37,1,0)==-14);
    long first=fork();
    if(first){check(reap(first));return 0;}
    check(!sub() && !pr(36,2,0) && sub()==1);
    if(ignore){
        word action[]={1,0,0,0};
        check(!four(134,17,action,0,8));
    }
    int fds[2];
    check(!call(59,fds,0,0));
    long self=call(172,0,0,0),mid=fork();
    if(!mid){
        closefd(fds[0]);
        if(ignore){
            word action[]={0,0,0,0};
            check(!four(134,17,action,0,8));
        }
        long leaf=fork();
        if(!leaf){
            closefd(fds[1]);
            if(!zombie){
                for(int i=0;i<100 && call(173,0,0,0)!=self;i++)later();
                check(call(173,0,0,0)==self);
            }
            return 0;
        }
        check(leaf>0);
        if(zombie){
            word info[16];
            check(!six(95,1,leaf,info,4|0x1000000,0,0)); // WEXITED | WNOWAIT
        }
        check(call(64,fds[1],&leaf,sizeof leaf)==sizeof leaf);
        return 0;
    }
    closefd(fds[1]);
    long leaf;
    check(call(63,fds[0],&leaf,sizeof leaf)==sizeof leaf);
    closefd(fds[0]);
    if(!ignore)check(reap(mid) && reap(leaf));
    check(call(260,-1,0,0)==-10);
    return 0;
}
static int auxv(char **env){
    unsigned char raw[448],proc[448],shortbuf[8]={0};
    long n=pr(AUXV,0,0);
    check(n==432 && pr(AUXV,1,1)==-14 && four(167,AUXV,0,0,1)==-22);
    raw[n]=0xa5;
    check(pr(AUXV,raw,sizeof raw)==n && raw[n]==0xa5);
    check(pr(AUXV,shortbuf,7)==n && !memcmp(raw,shortbuf,7) && !shortbuf[7]);
    long fd=call(56,-100,"/proc/self/auxv",0);
    check(fd>=0);
    long got=call(63,fd,proc,sizeof proc);
    check(got>16 && got<=n && !(got%16) && !memcmp(raw,proc,got));
    closefd(fd);
    char path[64];
    snprintf(path,sizeof path,"/proc/%ld/auxv",call(172,0,0,0));
    fd=call(56,-100,path,0);
    check(fd>=0 && call(63,fd,proc,sizeof proc)==got && !memcmp(raw,proc,got));
    closefd(fd);
    for(long i=got-16;i<n;i++)check(!raw[i]);
    while(*env)env++;
    volatile word *stack=(word *)(env+1);
    word was=*stack;
    *stack=0;
    check(pr(AUXV,proc,n)==n && !memcmp(raw,proc,n));
    *stack=was;
    long pid=fork();
    if(!pid){check(pr(AUXV,proc,n)==n && !memcmp(raw,proc,n));return 0;}
    check(reap(pid));
    return 0;
}
static int count(const char *s){
    static char text[65536];
    long fd=call(56,-100,"/proc/self/maps",0),len=0,n;
    if(fd<0)return -1;
    while((n=call(63,fd,text+len,sizeof text-1-len))>0)len+=n;
    call(57,fd,0,0);
    text[len]=0;
    int total=0;
    for(char *p=text;(p=strstr(p,s));p++)total++;
    return total;
}
static int names(word hint){
    long p=six(222,hint,5*P,3,0x100022,-1,0);
    check(p==(long)hint);
    check(!label(p,5*P-1,"arena") && count("[anon:arena]")==1);
    check(!label(p+P,1,"") && count("[anon:]")==1 && count("[anon:arena]")==2);
    check(!label(p+P,P,"arena") && count("[anon:arena]")==1);
    check(!call(226,p+P,P,1) && count("[anon:arena]")==3);
    check(!call(233,p+P,P,4) && count("[anon:arena]")==3);
    long pid=fork();
    if(!pid){
        check(count("[anon:arena]")==3);
        check(!label(p,5*P,0) && !count("[anon:arena]"));
        return 0;
    }
    check(reap(pid) && count("[anon:arena]")==3);
    check(!call(226,p+P,P,3));
    check(six(222,p+P,P,3,0x32,-1,0)==p+P && count("[anon:arena]")==2);
    check(!call(215,p+2*P,P,0) && label(p,5*P,"hole")==-12);
    check(count("[anon:hole]")==2 && !count("[anon:arena]"));
    check(!call(215,p,5*P,0) && !count("[anon:hole]"));
    return 0;
}
static int reserve(void){
    // Label a 32 GiB reservation and split it without touching a page.
    long p=six(222,0,32UL<<30,0,0x22,-1,0);
    check(p>0 && !label(p,32UL<<30,"bulk"));
    for(int i=0;i<2048;i++)check(!label(p+(2*i+1)*P,P,"one"));
    check(!label(p,32UL<<30,"joined"));
    check(count("[anon:joined]")==1 && !count("[anon:one]") && !count("[anon:bulk]"));
    check(!call(215,p,32UL<<30,0) && !count("[anon:joined]"));
    return 0;
}
static int mixed(char *self){
    long p=six(222,0,3*P,3,0x22,-1,0);
    check(p>0 && !label(p,3*P,"prior"));
    long fd=call(56,-100,self,0);
    check(fd>=0 && six(222,p+P,P,1,0x12,fd,0)==p+P);
    closefd(fd);
    check(label(p,3*P,"first")==-9);
    check(count("[anon:first]")==1 && count("[anon:prior]")==1);
    check(label(p+P,P,0)==-9);
    return 0;
}
static int limits(void){
    long p=six(222,0,P,3,0x22,-1,0);
    check(p>0 && !label(p,0,0) && label(p+1,0,0)==-22);
    check(label(p,-1,0)==-22 && label(p,1,1)==-14);
    check(six(167,VMA,1,p,P,1,0)==-22);
    check(label(p,P,"bad[")==-22 && label(p,P,"bad$")==-22 && label(p,P,"bad\n")==-22);
    char buf[81];
    for(int i=0;i<80;i++)buf[i]='a';
    buf[80]=0;
    check(label(p,P,buf)==-22);
    buf[79]=0;
    check(!label(p,P,buf) && count(buf)==1);
    check(label((word)limits & -P,1,"code")==-9);
    return 0;
}
int main(int argc,char **argv,char **env){
    check(argc==2);
    const char *mode=argv[1];
    if(!strcmp(mode,"thread"))return thread();
    if(!strcmp(mode,"shared"))return shared();
    if(!strcmp(mode,"policy"))return policy();
    if(!strcmp(mode,"live"))return adopt(0,0);
    if(!strcmp(mode,"zombie"))return adopt(1,0);
    if(!strcmp(mode,"ignore"))return adopt(1,1);
    if(!strcmp(mode,"auxv"))return auxv(env);
    if(!strcmp(mode,"dense"))return names(0xf000000);
    if(!strcmp(mode,"sparse"))return names(1UL<<38);
    if(!strcmp(mode,"reserve"))return reserve();
    if(!strcmp(mode,"mixed"))return mixed(argv[0]);
    if(!strcmp(mode,"limits"))return limits();
    if(!strcmp(mode,"exec")){
        check(!pr(36,1,0) && !pr(33,1,1) && !pr(29,75000,0) && !pr(41,1,2));
        char *args[]={argv[0],"after",0};
        call(221,argv[0],args,0);
        return 1;
    }
    check(!strcmp(mode,"after") && sub()==1 && pr(34,0,0)==1);
    check(pr(30,0,0)==75000 && pr(42,0,0)==3);
    return auxv(env);
}
