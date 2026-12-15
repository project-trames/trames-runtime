// SPDX-License-Identifier: GPL-3.0-or-later
// Run every case in a fresh process. Filters never affect the test driver.
#include "arm_probe.h"
#define ALLOW 0x7fff0000U
#define DENY(n) (0x50000U|(n))
#define TRAP 0x3002aU
#define KILL 0x80000000U
#define FILTER(p,f) call(277,1,f,p)
#define NN() six(167,38,1,0,0,0,0)
#define MODE() call(167,21,0,0)
#define GET() call(167,66,0,0)
#define SET(m) call(167,65,m,0)
#define PERS(n) call(92,n,0,0)
#define PID() call(172,0,0,0)
#define FORK() six(220,17,0,0,0,0,0)
#define MAP(addr,len,prot,flags) six(222,addr,len,prot,flags,-1,0)
#define PROTECT(addr,len,prot) call(226,addr,len,prot)
struct insn {unsigned short op; unsigned char yes,no; unsigned k;};
struct program {unsigned short count; struct insn *code;};
#define LD(n) {0x20,0,0,n}
#define JEQ(n,j) {0x15,0,j,n}
#define RET(n) {6,0,0,n}

static long filter(unsigned nr,unsigned action,int sync){
    struct insn b[]={LD(0),JEQ(nr,1),RET(action),RET(ALLOW)};
    struct program p={4,b};
    return FILTER(&p,sync);
}
static int has(const char *text){
    char buf[4096];
    int fd=call(56,-100,"/proc/self/status",0);
    long n=call(63,fd,buf,sizeof buf);
    call(57,fd,0,0);
    for(int i=0;i<n;i++){
        int j=0;
        while(text[j] && i+j<n && buf[i+j]==text[j])j++;
        if(!text[j])return 1;
    }
    return 0;
}
static int controls(void){
    unsigned actions[]={0,KILL,TRAP&~65535U,DENY(0),0x7ff00000,0x7ffc0000,ALLOW,0x12340000};
    for(int i=0;i<8;i++)check(call(277,2,0,&actions[i])==(i==7?-95:0));
    check(call(277,2,1,0)==-22 && call(277,2,0,-1)==-14);
    check(call(277,0,1,0)==-22 && call(277,0,0,1)==-22);
    check(!NN() && FILTER(-1,0)==-14 && FILTER(0,0x80000000U)==-22);
    struct insn bad[]={LD(1),RET(ALLOW)};
    struct program p={2,bad};
    check(FILTER(&p,0)==-22);
    bad[0].k=64;
    check(FILTER(&p,0)==-22);
    bad[0]=(struct insn){5,0,0,99};
    check(FILTER(&p,0)==-22);
    bad[0]=(struct insn){0x60,0,0,0};
    check(FILTER(&p,0)==-22);
    p.count=0;
    check(FILTER(&p,0)==-22);
    p.count=4097;
    check(FILTER(&p,0)==-22);
    p.count=1;p.code=(void *)-1;
    check(FILTER(&p,0)==-14 && MODE()==0);
    return 0;
}
static int limit(void){
    // Each earlier program also costs four instructions in the path budget.
    static struct insn code[4096];
    code[4095]=(struct insn)RET(ALLOW);
    struct program p={4096,code};
    check(!NN());
    for(int i=0;i<7;i++)check(!FILTER(&p,0));
    check(FILTER(&p,0)==-12 && MODE()==2);
    check(has("Seccomp_filters:\t7\n"));
    check(!filter(172,DENY(12),0) && PID()==-12);
    return 0;
}
static int chain(void){
    check(!NN() && !filter(172,DENY(27),0) && PID()==-27);
    check(MODE()==2 && !filter(172,DENY(41),0) && PID()==-41);
    check(!filter(172,ALLOW,0) && PID()==-41);
    check(!filter(178,DENY(65535),0) && call(178,0,0,0)==-4095);
    check(!filter(63,DENY(42),0) && call(63,-1,-1,4096)==-42);
    check(!filter(160,0x7ff00000,0) && call(160,-1,0,0)==-38);
    check(!filter(173,0x7ffc0000,0) && call(173,0,0,0)>=0);
    check(!filter(277,DENY(1),0) && FILTER(-1,0)==-1);
    check(call(167,22,1,0)==-22);
    return 0;
}
static int arguments(void){
    // Require the ARM64 audit architecture and both halves of argument 6.
    struct insn b[]={LD(4),JEQ(0xc00000b7,7),LD(0),JEQ(172,5),LD(56),
                     JEQ(0x76543210,3),LD(60),JEQ(0xfedcba98,1),RET(DENY(72)),RET(ALLOW)};
    struct program p={10,b};
    check(!NN() && !call(167,22,2,&p));
    b[8].k=ALLOW;
    check(PID()>0 && six(172,1,2,3,4,5,0x76543210)>0);
    check(six(172,1,2,3,4,5,0xfedcba9876543210UL)==-72);
    return 0;
}
static volatile unsigned seen;
static volatile word address;
static void trapped(int signo,unsigned *info,void *context){
    (void)context;
    if(signo==31 && info[0]==31 && info[1]==42 && info[2]==1 &&
       info[6]==172 && info[7]==0xc00000b7){
        address=((word)info[5]<<32)|info[4];
        seen++;
    }
}
static int trap(void){
    word action[]={(word)trapped,4,0,0};
    check(!four(134,31,action,0,8) && !NN() && !filter(172,TRAP,0));
    register long x0 asm("x0")=0x12345678,x8 asm("x8")=172;
    word pc;
    asm volatile("svc 0\n1: adr %1,1b":"+r"(x0),"=r"(pc):"r"(x8):"memory","cc");
    check(seen==1 && address==pc && x0==0x12345678);
    return 0;
}
static int killed(long pid,int sig){
    int status=-1;
    return pid>0 && call(260,pid,&status,0)==pid && (status&127)==sig;
}
static int fatal(void){
    for(int i=0;i<4;i++){
        long child=FORK();
        if(!child){
            check(!call(167,4,0,0) && !NN());
            if(i==2){
                word ignore[]={1,0,0,0};
                check(!four(134,31,ignore,0,8));
            }
            if(i==3){
                word mask=1UL<<30;
                check(!four(135,0,&mask,0,8));
            }
            check(!filter(172,i==0?0:i==1?KILL:TRAP,0));
            PID();
            return 99;
        }
        check(killed(child,31));
    }
    return 0;
}
static int strict(void){
    for(int i=0;i<2;i++){
        long child=FORK();
        if(!child){
            if(i)check(!call(167,22,1,0));
            else check(!call(277,0,0,0));
            check(call(64,-1,0,0)==-9);
            if(i)PID();
            call(93,0,0,0);
            return 99;
        }
        check(i?killed(child,9):reap(child));
    }
    return 0;
}
static int privilege(void){
    check(!call(146,1000,0,0) && MODE()==0);
    check(FILTER(-1,0)==-13 && filter(172,DENY(7),0)==-13);
    check(!NN() && !filter(172,DENY(7),0) && PID()==-7);
    check(has("NoNewPrivs:\t1\nSeccomp:\t2\nSeccomp_filters:\t1\n"));
    return 0;
}
static int inherit(void){
    check(!NN() && !filter(172,DENY(12),0) && !SET(1) && !PERS(0x20000));
    long pid=FORK();
    if(!pid){
        check(GET()==1 && PID()==-12 && PERS(-1)==0x20000);
        check(!filter(172,DENY(14),0));
        const char *args[]={"probe","verify",0};
        call(221,"/bin/probe",args,0);
        return 99;
    }
    check(reap(pid) && PID()==-12 && has("Seccomp_filters:\t1\n"));
    return 0;
}
static int verify(void){
    char uts[390];
    check(GET()==1 && PID()==-14 && has("Seccomp_filters:\t2\n"));
    check(PERS(-1)==0x20000 && !call(160,uts,0,0) && uts[130]=='2');
    check(PERS(8)==-22 && PERS(0)==0x20000 && !call(160,uts,0,0) && uts[130]=='6');
    return 0;
}
static int mdwe(void){
    check(GET()==0 && SET(2)==-22 && SET(4)==-22);
    check(call(167,65,1,1)==-22 && call(167,66,1,0)==-22);
    check(!SET(1) && !SET(1) && GET()==1 && SET(0)==-1 && SET(3)==-1);
    for(int i=0;i<2;i++){
        long len=i?64L<<20:8192;
        check(MAP(0,len,7,0x22)==-13);
        long p=MAP(0,len,5,0x22);
        check(p>0 && !PROTECT(p,len,5) && PROTECT(p,len,7)==-13);
        check(!PROTECT(p+4096,4096,1) && PROTECT(p,len,5)==-13);
        check(!PROTECT(p,4096,3) && PROTECT(p,4096,5)==-13);
        check(MAP(p,4096,7,0x32)==-13);
        *(volatile char *)p=42;
        check(!call(215,p,len,0));
    }
    return 0;
}
static int noinherit(void){
    check(!SET(3) && GET()==3 && SET(1)==-1);
    long child=FORK();
    if(!child){check(!GET());return 0;}
    check(reap(child) && GET()==3);
    return 0;
}
static int file_map(void){
    int fd=call(56,-100,"/bin/probe",0);
    check(fd>=0 && !SET(1));
    check(six(222,0,4096,7,2,fd,0)==-13);
    long p=six(222,0,4096,5,2,fd,0);
    check(p>0 && !PROTECT(p,4096,1) && PROTECT(p,4096,5)==-13);
    return 0;
}

static char stack[16384] __attribute__((aligned(16)));
static int ready[2],gate[2],live;
static volatile long peer_pid,peer_nnp,peer_mdwe,peer_done;
enum {SYNC,CONFLICT,THREAD_KILL,GROUP_KILL};
extern long spawn(word,void *,word,word,int *,word);
asm(".global spawn\nspawn:\n mov x8,#220\n svc 0\n cbnz x0,1f\n mov x0,x5\n b peer\n1: ret\n");
__attribute__((used,noreturn)) static void peer(int mode){
    if(mode==CONFLICT){
        if(NN() || filter(172,DENY(61),0))call(94,99,0,0);
    }
    char c;
    if(call(64,ready[1],"r",1)!=1 || call(63,gate[0],&c,1)!=1)call(94,98,0,0);
    peer_nnp=six(167,39,0,0,0,0,0);
    peer_mdwe=GET();
    peer_pid=PID();
    peer_done=1;
    call(93,0,0,0);
    __builtin_unreachable();
}
static int threads(int mode){
    char c;
    live=1;
    check(!call(59,ready,0,0) && !call(59,gate,0,0));
    long t=spawn(0x210f00,stack+sizeof stack,0,0,&live,mode);
    check(t>0 && call(63,ready[0],&c,1)==1 && !NN() && !SET(1));
    if(mode==THREAD_KILL || mode==GROUP_KILL){
        check(!filter(172,mode==THREAD_KILL?0:KILL,1));
    }else{
        long result=filter(172,DENY(62),1);
        if(mode==CONFLICT)check(result==t && MODE()==0 && PID()>0);
        else check(result==0 && MODE()==2 && PID()==-62);
    }
    check(call(64,gate[1],"g",1)==1);
    for(int i=0;i<100 && __atomic_load_n(&live,__ATOMIC_ACQUIRE);i++)later();
    check(!live && peer_nnp==1 && peer_mdwe==1);
    if(mode==THREAD_KILL)check(!peer_done);
    else check(peer_done && peer_pid==(mode==CONFLICT?-61:-62));
    return 0;
}
static int group(void){
    long p=FORK();
    if(!p){
        check(!call(167,4,0,0));
        return threads(GROUP_KILL);
    }
    check(killed(p,31));
    return 0;
}
int main(int argc,char **argv){
    check(argc==2);
    switch(argv[1][0]){
        case 'a':return arguments();
        case 'b':return chain();
        case 'c':return controls();
        case 'd':return mdwe();
        case 'e':return inherit();
        case 'f':return fatal();
        case 'g':return group();
        case 'i':return file_map();
        case 'k':return threads(THREAD_KILL);
        case 'l':return limit();
        case 'n':return noinherit();
        case 'p':return privilege();
        case 'r':return strict();
        case 's':return threads(SYNC);
        case 't':return trap();
        case 'u':return threads(CONFLICT);
        case 'v':return verify();
    }
    return 240;
}
