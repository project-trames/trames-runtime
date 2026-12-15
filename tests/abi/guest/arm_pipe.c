// SPDX-License-Identifier: GPL-3.0-or-later
// No libc calls. The same PIE runs under Alpine musl on Linux and Guest.
typedef unsigned long word;
struct vector { void *at; word length; };
struct pollfd { int fd; short events, ready; };
struct duration { long sec, ns; };
struct action { word handler, flags, restorer, mask; };
static inline long syscall5(long n, word a, word b, word c, word d, word e) {
    register word x0 asm("x0") = a, x1 asm("x1") = b, x2 asm("x2") = c;
    register word x3 asm("x3") = d, x4 asm("x4") = e, x8 asm("x8") = n;
    asm volatile("svc 0" : "+r"(x0) : "r"(x1), "r"(x2), "r"(x3), "r"(x4), "r"(x8) : "memory", "cc");
    return x0;
}
#define call(n,a,b,c) syscall5(n,(word)(a),(word)(b),(word)(c),0,0)
#define check(cond) do { if (!(cond)) return __LINE__; } while (0)
#define closefd(fd) check(call(57,fd,0,0)==0)
#define ctrl(fd,op,arg) call(25,fd,op,arg)
static int wait_for(int pid, int expected) {
    int status=-1;
    return call(260,pid,&status,0)==pid && status==expected;
}
static char data[16384], received[16384];
static volatile int seen;
static int restart_writer=-1;
static void handler(int signo) {
    seen=signo;
    if (restart_writer>=0) call(64,restart_writer,"s",1);
}

#include "arm_packet.h"
static int basics(void) {
    int rc=packets();
    if (rc) return rc;
    int p[2], n=-1;
    check(call(59,p,4,0)==-22);
    check(call(59,-1,0,0)==-14);
    check(call(59,p,0x80800,0)==0 && p[0]==3 && p[1]==4);
    int r=p[0], w=p[1];
    check(ctrl(r,1,0)==1 && ctrl(w,1,0)==1);
    word meta[16], alias[16];
    check(call(80,r,meta,0)==0 && call(80,w,alias,0)==0);
    check(meta[1]==alias[1] && (meta[2]&0170000)==0010000);
    check(call(29,r,0x5450,0)==0 && ctrl(r,1,0)==0 && ctrl(w,1,0)==1);
    check(call(29,r,0x5451,0)==0 && ctrl(r,1,0)==1);
    check(ctrl(r,3,0)==0x800 && ctrl(w,3,0)==0x801);
    check(ctrl(w,1031,1)==4096 && ctrl(r,1032,0)==4096);
    check(call(62,w,0,0)==-29);
    check(call(63,w,data,1)==-9 && call(64,r,data,1)==-9);
    check(call(63,r,data,1)==-11 && call(63,r,data,0)==0);
    check(call(64,w,-1,16)==-14 && call(63,r,data,1)==-11);
    int dup=call(23,w,0,0);
    check(dup==5 && ctrl(dup,1,0)==0);
    n=0;
    check(call(29,dup,0x5421,&n)==0 && ctrl(w,3,0)==1);
    check(call(29,dup,0x5421,-1)==-14 && ctrl(w,3,0)==1);
    check(ctrl(dup,4,0)==0 && ctrl(w,3,0)==1);
    check(ctrl(w,4,0x800)==0 && ctrl(dup,3,0)==0x801);
    check(call(64,w,"!",1)==1);
    struct vector vectors[]={{data,2048},{data,2048}};
    check(call(66,w,vectors,2)==-11);
    check(call(29,r,0x541b,&n)==0 && n==1);
    check(call(63,r,-1,1)==-14);
    check(call(63,r,data,1)==1 && data[0]=='!');
    check(call(66,w,vectors,2)==4096);
    check(call(29,w,0x541b,&n)==0 && n==4096);
    char tail[8];
    struct vector output[]={{tail,1},{received,4095}};
    check(call(65,r,output,2)==4096 && tail[0]=='!' && received[2047]=='!');
    struct duration now={0,0};
    struct pollfd fds[]={{r,1,0},{w,4,0},{-1,1,7},{61,1,0}};
    check(call(73,fds,4,&now)==2 && fds[0].ready==0 && fds[1].ready==4);
    check(fds[2].ready==0 && fds[3].ready==32);
    closefd(w);
    check(call(63,r,data,1)==-11);
    check(call(64,dup,"ok",2)==2);
    closefd(dup);
    check(call(73,fds,1,&now)==1 && fds[0].ready==17);
    check(call(63,r,tail,8)==2 && tail[1]=='k');
    check(call(63,r,tail,8)==0);
    closefd(r);
    return 0;
}

static int flow(void) {
    int p[2];
    check(call(59,p,0,0)==0 && ctrl(p[1],1031,4096)==4096);
    for (int i=0;i<16384;i++) data[i]=(char)(i*37+i/4096);
    long pid=call(220,17,0,0);
    check(pid>=0);
    if (!pid) {
        closefd(p[0]);
        struct duration pause={0,15000000};
        check(call(101,&pause,0,0)==0);
        struct vector v[]={{data,333},{data+333,16051}};
        check(call(66,p[1],v,2)==16384);
        return 0;
    }
    closefd(p[1]);
    struct duration timeout={1,0};
    struct pollfd fds[]={{p[0],1,0},{p[0],1,0}};
    check(call(73,fds,2,&timeout)==2 && fds[0].ready==1 && fds[1].ready==1);
    check(timeout.sec==0 && timeout.ns>0);
    for (int i=0;i<16384;) {
        long n=call(63,p[0],received+i,16384-i);
        check(n>0);
        i+=n;
    }
    for (int i=0;i<16384;i++) check(received[i]==data[i]);
    check(call(63,p[0],received,1)==0);
    check(wait_for(pid,0));
    closefd(p[0]);
    return 0;
}

static int broken(void) {
    int p[2];
    check(call(59,p,0,0)==0);
    closefd(p[0]);
    long pid=call(220,17,0,0);
    check(pid>=0);
    if (!pid) {
        call(64,p[1],data,1);
        return 1;
    }
    check(wait_for(pid,13));
    struct action sa={(word)handler,0,0,0};
    check(syscall5(134,13,(word)&sa,0,8,0)==0);
    check(call(64,p[1],data,1)==-32 && seen==13);
    seen=0;
    word mask=1<<12, pending=0;
    check(syscall5(135,0,(word)&mask,0,8,0)==0);
    check(call(64,p[1],data,1)==-32 && seen==0);
    check(call(136,&pending,8,0)==0 && (pending&mask));
    check(syscall5(135,1,(word)&mask,0,8,0)==0 && seen==13);
    sa.handler=1;
    check(syscall5(134,13,(word)&sa,0,8,0)==0);
    check(call(64,p[1],data,0)==0 && call(64,p[1],data,1)==-32);
    closefd(p[1]);
    return 0;
}

static int timeout(void) {
    int p[2];
    check(call(59,p,0,0)==0);
    struct pollfd item={p[0],1,-1};
    struct duration delay={0,1000000};
    check(call(73,&item,1,&delay)==0 && item.ready==0 && delay.ns==0);
    check(call(64,p[1],"!",1)==1 && call(63,p[0],data,1)==1);
    closefd(p[0]);
    closefd(p[1]);
    return 0;
}

static int interrupt(long mode) {
    int p[2];
    check(call(59,p,0,0)==0);
    int restart=mode==6, poll=mode==7;
    struct action sa={(word)handler,restart?0x10000000:0,0,0};
    check(syscall5(134,17,(word)&sa,0,8,0)==0);
    if (restart) restart_writer=p[1];
    word mask=1<<16;
    if (poll) check(syscall5(135,0,(word)&mask,0,8,0)==0);
    long pid=call(220,17,0,0);
    check(pid>=0);
    if (!pid) {
        struct duration pause={0,30000000};
        check(call(101,&pause,0,0)==0);
        return 0;
    }
    if (poll) {
        struct pollfd item={p[0],1,-1};
        struct duration delay={1,0};
        word tmp=0;
        check(syscall5(73,(word)&item,1,(word)&delay,(word)&tmp,8)==-4);
        check(syscall5(135,0,0,(word)&tmp,8,0)==0 && (tmp&mask));
    } else {
        long n=call(63,p[0],data,1);
        check(restart?(n==1 && data[0]=='s'):(n==-4));
    }
    check(seen==17 && wait_for(pid,0));
    closefd(p[0]);
    closefd(p[1]);
    return 0;
}

// Replace a numeric descriptor while a sibling sleeps in readv. Both
// the original open object and the user iovec metadata must stay pinned.
static char stack[16384] __attribute__((aligned(16)));
static struct vector vec;
static int old[2], other[2];
extern long spawn(word flags, void *top);
asm(".global spawn\nspawn:\n mov x8,#220\n svc 0\n cbz x0,peer\n ret\n");
__attribute__((used,noreturn)) static void peer(void) {
    struct duration pause={0,30000000};
    if (call(101,&pause,0,0) || call(24,other[0],old[0],0)!=old[0]) call(94,230,0,0);
    vec.at=data;
    if (call(64,old[1],"a",1)!=1 || call(64,other[1],"b",1)!=1) call(94,231,0,0);
    call(93,0,0,0);
    __builtin_unreachable();
}
static int reuse(void) {
    check(call(59,old,0,0)==0 && call(59,other,0,0)==0);
    vec.at=received;
    vec.length=1;
    check(spawn(0x10f00,stack+sizeof(stack))>0);
    check(call(65,old[0],&vec,1)==1 && received[0]=='a');
    check(call(63,old[0],data,1)==1 && data[0]=='b');
    return 0;
}

static int send_file(void) {
    int p[2];
    check(call(59,p,0,0)==0);
    int fd=call(56,-100,"etc/alpine-release",0);
    check(fd>=0);
    word off=2;
    check(syscall5(71,p[1],fd,(word)&off,3,0)==3 && off==5);
    check(call(62,fd,0,1)==0);
    check(call(63,p[0],data,3)==3 && data[0]=='2' && data[2]=='.');
    check(syscall5(71,p[1],fd,0,7,0)==7 && call(62,fd,0,1)==7);
    check(call(63,p[0],data,7)==7 && data[6]=='\n');
    return 0;
}

static int limits(void) {
    // Empty pipes only allocate descriptors, not 64 KiB of payload.
    // Exercise the actual soft limit and reuse after exhaustion.
    word allowed[2]={4096,4096};
    check(call(164,7,allowed,0)==0);
    static int p[2048][2];
    int n=0;
    for (;n<2048;n++) {
        long created=call(59,p[n],0,0);
        if (created==-24) break;
        check(created==0);
    }
    check(n==2046);
    // Force payload allocation independently of the fd limit. Each
    // successful write uses a new slot. ENOMEM must leave that slot free.
    int full=-1;
    for (int i=0;i<n && full<0;i++) {
        for (int page=0;page<16;page++) {
            long bytes=call(64,p[i][1],data,4096);
            if (bytes==-12) {
                full=i;
                int queued=-1;
                check(call(29,p[i][0],0x541b,&queued)==0 && queued==page*4096);
                break;
            }
            check(bytes==4096);
        }
    }
    check(full>0);
    closefd(p[0][0]);
    closefd(p[0][1]);
    check(call(64,p[full][1],data,4096)==4096);
    check(call(59,p[0],0,0)==0 && p[0][0]==3 && p[0][1]==4);
    for (int i=0;i<n;i++) {
        closefd(p[i][0]);
        closefd(p[i][1]);
    }
    // Force exactly one free slot regardless of the boot soft limit.
    word limit[2]={64,64};
    check(call(164,7,limit,0)==0);
    for (int fd=3;fd<63;fd++) check(call(23,1,0,0)==fd);
    check(call(59,p,0,0)==-24);
    check(call(23,1,0,0)==63);
    return 0;
}

static int exec_pipe(void) {
    int p[2];
    check(call(59,p,0x80000,0)==0 && p[0]==3 && p[1]==4);
    check(ctrl(p[0],2,0)==0);
    char *argv[13];
    for (int i=0;i<12;i++) argv[i]="bin/probe";
    argv[12]=0;
    call(221,argv[0],argv,0);
    return 249;
}

__attribute__((used)) static int run(long mode) {
    switch (mode) {
        case 1:return basics();
        case 2:return flow();
        case 3:return broken();
        case 4:return timeout();
        case 5:case 6:case 7:return interrupt(mode);
        case 8:return reuse();
        case 9:return send_file();
        case 10:return limits();
        case 11:return exec_pipe();
        case 12:
            check(ctrl(4,1,0)==-9 && call(63,3,data,1)==0);
            return 0;
        default:return 250;
    }
}

// Direct musl invocation can leave SP eight bytes off alignment.
asm(".global _start\n_start:\n mov x9,sp\n ldr x0,[x9]\n and sp,x9,#-16\n bl run\n mov x8,#94\n svc 0\n");
