// SPDX-License-Identifier: GPL-3.0-or-later
// Identical PIE for Linux and the ARM Guest. No libc startup or syscall
// wrappers. Run with loader rseq registration disabled for this probe only.
typedef unsigned long word;
static inline long svc(long n, word a, word b, word c, word d, word e, word f) {
    register word x0 asm("x0") = a, x1 asm("x1") = b, x2 asm("x2") = c;
    register word x3 asm("x3") = d, x4 asm("x4") = e, x5 asm("x5") = f, x8 asm("x8") = n;
    asm volatile("svc 0" : "+r"(x0) : "r"(x1), "r"(x2), "r"(x3), "r"(x4), "r"(x5), "r"(x8) : "memory", "cc");
    return x0;
}
#define call(n,a,b,c) svc(n,(word)(a),(word)(b),(word)(c),0,0,0)
#define four(n,a,b,c,d) svc(n,(word)(a),(word)(b),(word)(c),(word)(d),0,0)
#define check(cond) do { if (!(cond)) return __LINE__; } while (0)
#define map(a,n,p,f,fd,o) svc(222,(word)(a),n,p,f,fd,o)
static int wait_for(int pid, int expected) {
    int status=-1;
    return call(260,pid,&status,0)==pid && (status&~128)==expected;
}
static long spawn(void) { return call(220,17,0,0); }
static void quit(int status) { call(94,status,0,0); __builtin_unreachable(); }

static volatile word expected_address;
static volatile int caught;
static void repair(int sig, const word *info, void *context) {
    (void)context;
    word at=expected_address;
    if ((int)info[1]!=2 || info[2]!=at || caught) quit(201);
    if (sig==7) {
        if (map(at,4096,3,0x32,-1,0)!=(long)at) quit(202);
    } else if (call(226,at,4096,3)!=0) quit(203);
    caught=sig;
}

static int mapping(void) {
    const word n=6*1024*1024;
    volatile unsigned char *p=(void *)map(0,n,3,0x22,-1,0);
    check((long)p>0);
    for(word off=0;off<n;off+=65536) {check(!p[off]); p[off]=42;}
    check(map(p,4096,3,0x100022,-1,0)==-17);
    check(call(226,p,4096,0)==0);
    long pid=spawn();
    if(!pid) quit(p[0]);
    check(pid>0 && wait_for(pid,11));
    word action[4]={(word)repair,4,0,0}, reset[4]={0};
    expected_address=(word)p;
    check(four(134,11,action,0,8)==0);
    check(p[0]==42 && caught==11);
    check(four(134,11,reset,0,8)==0);
    caught=0;
    check(map(p,4096,3,0x32,-1,0)==(long)p && !p[0]);
    volatile unsigned *code=(void *)p;
    code[0]=0x52800540; // mov w0, #42
    code[1]=0xd65f03c0; // ret
    check(call(226,p,4096,4)==0 && ((int (*)(void))p)()==42);
    check(call(215,p,n,0)==0);

    long fd=call(56,-100,"sample",0);
    check(fd==3);
    check(four(223,fd,0,0,2)==0 && four(223,fd,0,1,6)==-22);
    check(map(0,4096,3,1,fd,0)==-13);
    check(map(0,4096,1,2,fd,1)==-22);
    check(map(0,4096,1,2,-1,0)==-9);
    volatile unsigned char *q=(void *)map(0,4096,1,1,fd,4096);
    check((long)q>0 && call(226,q,4096,3)==-13);
    p=(void *)map(0,12288,3,2,fd,0);
    check((long)p>0 && call(57,fd,0,0)==0);
    check(call(23,0,0,0)==fd);
    check(p[0]=='A' && p[4095]=='A' && p[4096]=='B' && p[4097]==0);
    p[4096]='X';
    check(q[0]=='B' && call(233,p+4096,4096,4)==0 && p[4096]=='B');
    pid=spawn();
    if(!pid) quit(p[8192]);
    check(pid>0 && wait_for(pid,7));
    expected_address=(word)(p+8192);
    check(four(134,7,action,0,8)==0);
    check(p[8192]==0 && caught==7);
    check(four(134,7,reset,0,8)==0);
    check(call(215,p,12288,0)==0 && call(215,q,4096,0)==0);
    check(call(57,fd,0,0)==0);
    return 0;
}

static unsigned seq[8] __attribute__((aligned(32)));
static volatile int parent_tid,child_tid;
static volatile word head[3],node[2],pending[2];
static int registration(void) {
    word addr=0,len=0;
    check(call(99,head,23,0)==-22 && call(99,head,24,0)==0);
    check(call(100,0,&addr,&len)==0 && addr==(word)head && len==24);
    check(call(100,0,-1,&len)==-14 && call(100,99999999,&addr,&len)==-3);
    check(four(293,seq,31,0,123)==-22);
    check(four(293,seq,32,0,123)==0 && seq[0]==seq[1]);
    check(four(293,seq,32,0,123)==-16);
    long pid=svc(220,0x1300011,0,(word)&parent_tid,0,(word)&child_tid,0);
    if(!pid) {
        if(child_tid!=call(178,0,0,0) || parent_tid!=0) quit(1);
        if(call(100,0,&addr,&len)!=0 || addr!=0) quit(2);
        if(four(293,seq,32,1,123)!=0) quit(3);
        quit(0);
    }
    check(pid>0 && parent_tid==pid && child_tid==0 && wait_for(pid,0));
    check(four(293,seq,32,1,123)==0 && seq[1]==~0u);
    // vfork: parent must not return until both robust entries are
    // released, even though the child yields before exiting.
    pid=call(220,0x4111,0,0);
    if(!pid) {
        head[0]=(word)node; head[1]=8; head[2]=(word)pending;
        node[0]=(word)head;
        node[1]=pending[1]=call(178,0,0,0);
        if(call(99,head,24,0)!=0) quit(4);
        call(124,0,0,0);
        quit(0);
    }
    check(pid>0 && node[1]==0x40000000 && pending[1]==0x40000000);
    check(wait_for(pid,0));
    check(call(99,0,24,0)==0);
    return 0;
}

static int setup(void) {
    word tv[2],zone=1;
    check(call(169,tv,&zone,0)==0 && tv[0]>0 && tv[1]<1000000);
    check(call(169,0,0,0)==0 && call(169,0,-1,0)==-14);
    check(call(48,-100,"sample",4)==0 && call(48,-100,"absent",0)==-2);
    check(call(48,-100,"sample",1)==-13);
    check(four(439,-100,"sample",4,0x200)==0 && four(439,-100,"",4,0x1000)==0);
    check(four(439,-100,"sample",8,0)==-22 && four(439,-100,"sample",0,1)==-22);
    word *p=(void *)map(0,16384,3,0x22,-1,0);
    check((long)p>0 && call(278,p,9000,0)==9000 && p[0]!=p[512] && p[512]!=p[1024]);
    check(call(278,p,1,6)==-22 && call(278,-1,1,0)==-14);
    check(call(226,p+1536,4096,0)==0 && call(278,p+1024,8192,0)==4096);
    check(call(215,p,16384,0)==0);
    word old[2],cur[2],low[2];
    check(call(163,7,old,0)==0 && old[0]>=4);
    low[0]=3; low[1]=old[1];
    check(four(261,0,7,low,cur)==0 && cur[0]==old[0]);
    int fds[2];
    check(call(23,1,0,0)==-24 && call(59,fds,0,0)==-24);
    check(call(56,-100,"sample",0)==-24);
    long pid=spawn();
    if(!pid) quit(call(164,7,old,0)!=0 || call(23,1,0,0)!=3);
    check(pid>0 && wait_for(pid,0) && call(23,1,0,0)==-24);
    check(call(164,7,old,0)==0 && call(163,99,cur,0)==-22);
    check(four(261,99999999,7,0,cur)==-3 && call(164,7,-1,0)==-14);
    return 0;
}

__attribute__((used)) static int run(void) {
    int result=mapping();
    if(!result) result=registration();
    if(!result) result=setup();
    return result;
}
asm(".global _start\n_start:\n bl run\n mov x8,#94\n svc 0\n");
