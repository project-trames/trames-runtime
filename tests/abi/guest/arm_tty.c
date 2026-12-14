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
    return call(260,pid,&status,0)==(pid<0?-pid:pid) && status==expected;
}
static volatile int seen, count, code, value;
static void handler(int signo, int *info) {
    seen=signo;
    code=info[2];
    value=info[6];
    count++;
}
#define ioctl(cmd,arg) call(29,0,cmd,arg)
static int groups(void) {
    long me=call(172,0,0,0),tid=call(178,0,0,0);
    int pg=0,sid=0;
    check(ioctl(0x540f,&pg)==0 && pg==call(155,0,0,0));
    check(ioctl(0x5429,&sid)==0 && sid==call(156,me,0,0));
    check(call(155,-1,0,0)==-3 && call(156,-1,0,0)==-3);
    check(call(154,0,-1,0)==-22 && call(157,0,0,0)==-1);
    check(ioctl(0x5410,&pg)==0);
    int bad=-1;
    check(ioctl(0x5410,&bad)==-22 && ioctl(0x5410,-1)==-14);
    check(call(129,me,65,0)==-22 && call(130,0,2,0)==-22);
    check(call(131,me,-1,0)==-22 && call(131,me+1,tid,0)==-3);
    check(call(130,tid,0,0)==0 && call(129,0,0,0)==0);
    check(call(138,me,10,-1)==-14 && syscall5(240,me,tid,10,-1,0)==-14);
    struct action a={(word)handler,4,0,0};
    check(syscall5(134,10,(word)&a,0,8,0)==0);
    check(call(129,me,10,0)==0 && seen==10 && code==0 && count==1);
    check(call(130,tid,10,0)==0 && code==-6 && count==2);
    check(call(131,me,tid,10)==0 && code==-6 && count==3);
    int info[32]={0};
    info[2]=-1;
    info[6]=45;
    check(call(138,me,10,info)==0 && code==-1 && value==45 && count==4);
    info[6]=46;
    check(syscall5(240,me,tid,10,(word)info,0)==0 && value==46 && count==5);
    word mask=1<<9,pending=0;
    check(syscall5(135,0,(word)&mask,0,8,0)==0);
    check(call(130,tid,10,0)==0 && call(130,tid,10,0)==0 && count==5);
    check(call(136,&pending,8,0)==0 && (pending&mask));
    check(syscall5(135,1,(word)&mask,0,8,0)==0 && count==6);
    long pid=call(220,17,0,0);
    check(pid>=0);
    if (!pid) {
        long id=call(172,0,0,0);
        check(call(157,0,0,0)==id && call(155,0,0,0)==id && call(156,0,0,0)==id);
        check(call(154,0,0,0)==-1 && call(56,-100,"/dev/tty",2)==-6);
        return 0;
    }
    check(wait_for(pid,0));
    pid=call(220,17,0,0);
    check(pid>=0);
    if (!pid) {
        check(call(154,0,0,0)==0);
        check(call(129,call(172,0,0,0),19,0)==0);
        return 0;
    }
    int status=0;
    check(call(260,pid,&status,2)==pid && status==((19<<8)|127));
    check(call(155,pid,0,0)==pid && call(156,pid,0,0)==sid);
    check(call(129,-pid,18,0)==0 && wait_for(pid,0));
    check(call(129,pid,0,0)==-3);
    pid=call(220,17,0,0);
    check(pid>=0);
    if (!pid) {
        check(call(154,0,0,0)==0);
        char c;
        call(63,0,&c,1);
        return 248;
    }
    check(call(260,pid,&status,2)==pid && status==((21<<8)|127));
    check(call(129,-pid,9,0)==0 && wait_for(-pid,9));
    return 0;
}

static int terminal(int guest) {
    word meta[16],attr[6],win=0;
    long fd=call(56,-100,"/dev/tty",2);
    check(fd>=3 && call(80,fd,meta,0)==0 && (meta[2]&0170000)==0020000);
    check(call(62,fd,0,0)==-29);
    check(ioctl(0x5401,attr)==0 && ioctl(0x5401,-1)==-14 && ioctl(0x5402,-1)==-14);
    check(ioctl(0x5402,attr)==0 && ioctl(0x5403,attr)==0 && ioctl(0x5404,attr)==0);
    check(ioctl(0x802c542a,attr)==0 && ioctl(0x402c542b,attr)==0);
    check(ioctl(0x402c542c,attr)==0 && ioctl(0x402c542d,attr)==0);
    check(ioctl(0x540b,3)==-22 && ioctl(0x540b,2)==0);
    check(ioctl(0x5413,&win)==0);
    win=(91<<16)|31;
    check(ioctl(0x5414,&win)==0);
    win=0;
    check(ioctl(0x5413,&win)==0 && win==((91<<16)|31));
    int zero=-1;
    check(ioctl(0x5411,&zero)==0 && zero==0);
    check(ctrl(fd,4,0x800)==0);
    char in[16];
    check(call(63,fd,in,1)==-11 && call(63,fd,in,0)==0);
    closefd(fd);
    struct pollfd p={0,1,0};
    struct duration timeout={0,5000000};
    check(call(73,&p,1,&timeout)==0 && p.ready==0);
    struct vector v[]={{"READY",5},{"\n",1}};
    check(call(66,1,v,2)==6);
    check(call(73,&p,1,0)==1 && (p.ready&1));
    int n=-1;
    check(ioctl(0x541b,&n)==0 && n==4);
    // The ABI rejects an out-of-range iovec before the line discipline
    // starts. A missing mapping within range faults during the actual copy.
    check(call(63,0,-1,1)==-14 && ioctl(0x541b,&n)==0 && n==4);
    struct vector fault[]={{in,1},{(void *)-1,1}};
    check(call(65,0,fault,2)==-14 && ioctl(0x541b,&n)==0 && n==4);
    if (guest) {
        fault[1].at=0;
        check(call(65,0,fault,2)==1 && in[0]=='a');
    } else check(call(63,0,in,1)==1 && in[0]=='a');
    struct vector r[]={{in,1},{in+1,5}};
    check(call(65,0,r,2)==3 && in[0]=='b' && in[1]=='c' && in[2]=='\n');
    check(call(64,1,"EOF?\n",5)==5 && call(63,0,in,1)==0);
    unsigned char *term=(unsigned char *)attr;
    check(ioctl(0x5401,attr)==0);
    term[12]&=~10;
    term[23]=64;
    check(ioctl(0x5402,attr)==0);
    check(call(64,1,"RAW\n",4)==4);
    char packet[256];
    for (int left=2048;left>0;) {
        long size=call(63,0,packet,left>256?256:left);
        check(size>0 && size<=left);
        for(int i=0;i<size;i++) check(packet[i]=='x');
        left-=size;
    }
    check(call(64,1,"DONE\n",5)==5);
    return 0;
}
__attribute__((used)) static int run(long argc) {
    if (argc==3) {
        struct duration pause={10,0};
        check(call(64,1,"SLEEPING\n",9)==9);
        call(101,&pause,0,0);
        return 251;
    }
    long initial=call(172,0,0,0);
    int result=groups();
    if (result || call(172,0,0,0)!=initial) return result;
    return terminal(argc==2);
}
// Direct musl invocation can leave SP eight bytes off alignment.
asm(".global _start\n_start:\n mov x9,sp\n ldr x0,[x9]\n and sp,x9,#-16\n bl run\n mov x8,#94\n svc 0\n");
