// SPDX-License-Identifier: GPL-3.0-or-later
#include "arm_probe.h"
struct lock { unsigned short kind,whence; int pad; long start,len; int owner,end; };
_Static_assert(sizeof(struct lock)==32,"LP64 flock");
#define path "tmp/locks"
#define open(p,f) four(56,-100,p,f,0600)
#define file() open(path,66)
#define fork() call(220,17,0,0)
#define pid() call(172,0,0,0)
#define flock(fd,op) call(32,fd,op,0)
#define record(fd,cmd,type,off,len) call(25,fd,cmd,(&(struct lock){type,0,0,off,len,0,0}))
#define set(fd,k,s,n) record(fd,6,k,s,n)
#define ofd(fd,k,s,n) record(fd,37,k,s,n)
#define lockwait(fd,k,s,n) record(fd,7,k,s,n)
#define ofdwait(fd,k,s,n) record(fd,38,k,s,n)
#define trywrite(fd) ofd(fd,1,0,0)
#define drop(fd) ofd(fd,2,0,0)

static int errors(void) {
    long f=file(),ro=open(path,0),wo=open(path,1),p=open(path,0x200000);
    check(f>=0 && ro>=0 && wo>=0 && p>=0);
    check(call(25,-1,5,0)==-9 && call(25,p,7,0)==-9 && flock(p,2)==-9);
    check(call(25,f,6,0)==-14 && call(25,f,5,-1)==-14);
    check(set(ro,1,0,1)==-9 && ofd(wo,0,0,1)==-9);
    check(record(ro,5,1,0,1)==0 && record(wo,36,0,0,1)==0);
    check(record(f,5,2,0,0)==-22 && set(f,3,1,1)==-22);
    check(set(f,1,-1,0)==-22 && set(f,0,2,-3)==-22);
    check(set(f,1,__LONG_MAX__,2)==-75 && flock(f,3)==-22);
    struct lock r={.kind=1,.owner=1};
    for(int cmd=36;cmd<=38;cmd++) check(call(25,f,cmd,&r)==-22);
    r.whence=3;
    check(call(25,f,6,&r)==-22);
    return 0;
}

static int ranges(void) {
    long a=file(),b=file();
    check(a>=0 && b>=0 && !call(46,a,90,0) && call(62,a,30,0)==30);
    struct lock r={1,1,0,10,-5,0,0};
    check(!call(25,a,6,&r) && !set(b,1,40,5));
    r=(struct lock){0,2,123,-55,1,0,456};
    check(!call(25,b,36,&r) && r.kind==1 && !r.whence && r.start==35 && r.len==10);
    check(r.owner==pid() && r.pad==123 && r.end==456);
    check(!set(a,2,38,2) && !ofd(b,1,38,2) && set(a,0,38,1)==-11);
    r=(struct lock){.kind=0,.start=38,.len=1};
    check(!call(25,a,5,&r) && r.owner==-1 && r.start==38 && r.len==2);
    check(!drop(b) && !set(a,2,0,0) && !ofd(a,0,__LONG_MAX__,1));
    r=(struct lock){.kind=1};
    check(!call(25,b,36,&r) && r.owner==-1 && r.start==__LONG_MAX__ && !r.len);
    r=(struct lock){1,1,91,123,2,0,93};
    check(!call(25,b,36,&r) && r.kind==2 && r.whence==1 && r.start==123 && r.len==2);
    check(r.pad==91 && !r.owner && r.end==93);
    return 0;
}

static int growth(void) {
    long a=file(),b=file();
    check(a>=0 && b>=0);
    for(int i=0;i<4096;i++) check(!set(a,1,4*i,3));
    check(!set(a,2,1,1) && !ofd(b,1,1,1));
    check(set(a,1,1,3)==-11 && !drop(b));
    check(!set(a,1,1,3));
    struct lock q={.kind=1};
    check(!call(25,b,36,&q) && q.start==0 && q.len==7 && q.owner==pid());
    closefd(a);
    check(!trywrite(b));
    return 0;
}

static int aliases(void) {
    long f=file();
    check(f>=0 && !six(37,-100,path,-100,"tmp/alias",0,0));
    long b=open("tmp/alias",2),c=file(),p=open(path,0x200000);
    check(b>=0 && c>=0 && p>=0 && !set(f,1,0,0) && trywrite(b)==-11);
    closefd(p);
    check(trywrite(b)==-11);
    closefd(c);
    check(!trywrite(b) && !drop(b));
    c=call(23,f,0,0);
    check(c>=0 && !set(f,0,0,0) && call(24,f,c,0)==c && !trywrite(b) && !drop(b));
    check(!set(f,0,0,0) && !call(436,c,c,4) && trywrite(b)==-11);
    check(!call(436,c,c,0) && !trywrite(b) && !drop(b));
    check(!trywrite(f) && !call(35,-100,path,0));
    c=file();
    check(c>=0 && !trywrite(c) && trywrite(b)==-11);
    closefd(f);
    check(!trywrite(b));
    return 0;
}

static int descriptions(void) {
    long a=file(),b=file(),c=call(23,a,0,0);
    check(a>=0 && b>=0 && c>=0 && !trywrite(a));
    check(!flock(a,1) && !flock(b,1) && flock(a,6)==-11);
    check(!flock(b,6) && flock(c,5)==-11 && !flock(b,8));
    check(!flock(c,2) && !trywrite(c) && trywrite(b)==-11);
    closefd(a);
    check(flock(b,6)==-11 && trywrite(b)==-11);
    closefd(c);
    check(!flock(b,6) && !trywrite(b));
    return 0;
}

static int inherited(void) {
    long a=file(),b=file(),parent=pid();
    check(a>=0 && b>=0 && !set(a,1,0,8) && !ofd(a,1,8,8) && !flock(a,2));
    long child=fork();
    check(child>=0);
    if(!child) {
        struct lock r={.kind=1};
        check(!call(25,a,5,&r) && r.owner==parent && !r.start && r.len==8);
        check(set(a,1,0,1)==-11 && !ofd(a,1,8,8) && ofd(b,1,8,1)==-11);
        check(!flock(a,6) && flock(b,6)==-11 && !flock(a,8) && !drop(a));
        closefd(a);
        check(set(b,0,0,1)==-11);
        return 0;
    }
    check(reap(child) && !ofd(b,1,8,8) && !flock(b,6) && ofd(b,1,0,1)==-11);
    return 0;
}

static volatile int seen;
static void handler(int sig) { seen=sig; }
struct action { word handler,flags,restorer,mask; };
static int blocking(int mode) {
    int ready[2]; char byte;
    long a=file(),b=file();
    check(a>=0 && b>=0 && !call(59,ready,0,0));
    check(mode==2 ? !flock(a,2) : !set(a,1,0,0));
    long child=fork();
    check(child>=0);
    if(!child) {
        closefd(a);
        struct action act={(word)handler,mode==4?0x10000000:0,0,0};
        check(!four(134,10,&act,0,8));
        check(call(64,ready[1],"x",1)==1);
        long rc=mode==2 ? flock(b,2) : mode==1 ? ofdwait(b,1,0,0) : lockwait(b,1,0,0);
        check(rc==(mode==3?-4:0) && seen==(mode>=3?10:0));
        return 0;
    }
    check(call(63,ready[0],&byte,1)==1 && !later());
    if(mode>=3) check(!call(129,child,10,0) && !later());
    if(mode!=3) closefd(a);
    check(reap(child));
    return 0;
}

static int cycle(void) {
    int p[2],st; char c;
    long a=file();
    check(a>=0 && !call(59,p,0,0) && !set(a,1,0,1));
    long child=fork();
    check(child>=0);
    if(!child) {
        check(!set(a,1,1,1) && call(64,p[1],"x",1)==1);
        long r=lockwait(a,1,0,1);
        check(!r || r==-35);
        return r==-35 ? 77:0;
    }
    check(call(63,p[0],&c,1)==1);
    long r=lockwait(a,1,1,1);
    check(!r || r==-35);
    closefd(a);
    check(four(260,child,&st,0,0)==child && st==(r==-35 ? 0:77<<8));
    return 0;
}

static int sqlite(void) {
    long a=file(),b=file();
    check(a>=0 && b>=0);
    long pending=0x40000000;
    check(!set(a,0,pending,1) && !set(a,0,pending+2,510));
    check(!set(a,2,pending,1) && !set(a,1,pending+1,1));
    check(!ofd(b,0,pending+2,510) && set(a,1,pending+2,510)==-11);
    check(!drop(b) && !set(a,1,pending+2,510) && !set(a,0,pending+2,510));
    check(!set(a,2,pending,2) && !set(a,2,0,0) && !trywrite(b));
    return 0;
}

static int mapped(void) {
    long a=file(),b=file(),source=open("tmp/getlk",66);
    check(a>=0 && b>=0 && source>=0 && !call(46,a,4096,0));
    struct lock r={.kind=1,.start=7,.len=8};
    check(!call(46,source,8192,0) && four(68,source,&r,sizeof r,4080)==sizeof r);
    long buf=six(222,0,8192,3,2,source,0);
    long map=six(222,0,4096,1,2,a,0);
    check(buf>0 && map>0 && !trywrite(a) && !flock(a,2));
    closefd(a);
    check(trywrite(b)==-11 && flock(b,6)==-11);
    struct lock *out=(struct lock *)(buf+4080);
    check(!call(25,b,5,out) && out->kind==1 && !out->start && !out->len && out->owner==-1);
    check(!call(215,map,4096,0) && !trywrite(b) && !flock(b,6));
    check(!call(226,buf,8192,1) && call(25,b,5,out)==-14);
    check(!call(215,buf,8192,0));
    return 0;
}

static char stack[16384] __attribute__((aligned(16)));
static int joined=1;
static long fd;
static long blocker=-1,replacement;
extern long spawn(word flags,void *top,word ptid,word tls,int *ctid);
asm(".global spawn\nspawn:\n mov x8,#220\n svc 0\n cbz x0,peer\n ret\n");
__attribute__((used,noreturn)) static void peer(void) {
    if(blocker>=0) {
        if(later() || call(24,replacement,fd,0)!=fd || drop(blocker)) call(94,231,0,0);
        call(93,0,0,0);
        __builtin_unreachable();
    }
    // The shared files_struct can change the original lock. An unshared
    // copy with the same TGID cannot. Its teardown must release only its own.
    if (set(fd,1,0,1) || call(436,1000,1001,2) || set(fd,1,0,1)!=-11 ||
        set(fd,1,1,1)) call(94,230,0,0);
    call(93,0,0,0);
    __builtin_unreachable();
}
static int reuse(int by_ofd) {
    blocker=file();
    fd=file();
    long pin=call(23,fd,0,0);
    replacement=open("tmp/other",66);
    check(blocker>=0 && fd>=0 && pin>=0 && replacement>=0 && !trywrite(blocker));
    check(spawn(0x210f00,stack+sizeof stack,0,0,&joined)>0);
    long result=by_ofd?ofdwait(fd,1,0,1):lockwait(fd,1,0,1);
    for(int i=0;i<200 && __atomic_load_n(&joined,__ATOMIC_ACQUIRE);i++) later();
    check(!joined && result==(by_ofd?0:-9));
    check(trywrite(blocker)==(by_ofd?-11:0));
    closefd(pin);
    check(!trywrite(blocker));
    return 0;
}

static int threads(void) {
    fd=file();
    long b=file();
    check(fd>=0 && b>=0 && !set(fd,0,0,1));
    check(spawn(0x210f00,stack+sizeof stack,0,0,&joined)>0);
    for(int i=0;i<200 && __atomic_load_n(&joined,__ATOMIC_ACQUIRE);i++) later();
    check(!joined && ofd(b,0,0,1)==-11 && !ofd(b,1,1,1));
    return 0;
}

static int replace(void) {
    long f=file(),b=open(path,2|CE);
    check(f==3 && b==4 && !set(f,1,0,1) && !ofd(b,1,1,1) && !flock(b,2));
    char *args[]={"/bin/probe","post",0},*env[]={0};
    check(call(221,"/missing",args,env)==-2 && ofd(b,1,0,1)==-11);
    call(221,args[0],args,env);
    return 231;
}

static int post(void) {
    check(call(25,4,1,0)==-9 && !trywrite(3) && !flock(3,6));
    return 0;
}

static int exit_release(void) {
    long a=file();
    check(a>=0);
    for (int i=0;i<6;i++) {
        long child=fork();
        check(child>=0);
        if (!child) {
            long b=file();
            check(b>=0 && !set(a,1,0,1) && !ofd(b,1,1,1) && !flock(b,6));
            return 0;
        }
        check(reap(child) && !trywrite(a) && !flock(a,6) && !drop(a) && !flock(a,8));
    }
    return 0;
}

int main(int argc,char **argv) {
    check(argc==2);
    switch(argv[1][0]) {
    case 'g':return growth();
    case 'u':return reuse(0);
    case 'v':return reuse(1);
    case 'e':return errors();
    case 'r':return ranges();
    case 'a':return aliases();
    case 'd':return descriptions();
    case 'i':return inherited();
    case 'c':return cycle();
    case 's':return sqlite();
    case 'm':return mapped();
    case 't':return threads();
    case 'x':return replace();
    case 'p':return post();
    case 'f':return exit_release();
    case '0':case '1':case '2':case '3':case '4':return blocking(argv[1][0]-'0');
    }
    return 1;
}
