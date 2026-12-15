// SPDX-License-Identifier: GPL-3.0-or-later
// Native cases operate only below a private scratch directory.
#include "arm_probe.h"
#define cwd -100
#define shared (1<<20)
#define slave (1<<19)
#define private (1<<18)
#define unbindable (1<<17)
#define rec 16384
#define bind 4096
#define mount(s,t,k,f) six(40,s,t,k,f,0,0)
#define um(t,f) call(39,t,f,0)
#define tmp(t) mount("tmpfs",t,"tmpfs",0)
#define change(t,f) mount(0,t,0,f)
#define alias(s,t) mount(s,t,0,bind)
#define mk(t) call(34,cwd,t,0755)
#define fd(t) call(56,cwd,t,0)
#define tree(t,f) call(428,cwd,t,1|(f))
#define attach(d,t) six(429,d,"",cwd,t,4,0)
#define attr(t,f,set,prop) six(442,cwd,t,f,((word[]){set,0,prop,0}),32,0)
#define exists(t) (four(79,cwd,t,buf,0)==0)
static word buf[32];

static int peers(void){
    check(!tmp("a") && !mk("a/x") && !change("a",shared) && !alias("a","b"));
    check(!tmp("b/x") && !mk("b/x/file") && exists("a/x/file"));
    word a[32],b[32];
    check(!six(291,cwd,"a/x",0,0x1100,a,0) && !six(291,cwd,"b/x",0,0x1100,b,0));
    check(a[18]!=b[18] && a[17]==b[17] && a[4]==b[4]);
    check(!change("a/x",bind|32|1) && mk("a/x/no")==-30);
    check(!mk("b/x/yes") && exists("a/x/yes"));
    check(!um("a/x",0) && !exists("b/x/file"));
    check(!tmp("a/x") && !mk("a/x/z") && exists("b/x/z"));
    check(!um("b/x",0) && !exists("a/x/z"));
    return 0;
}
static int busy(void){
    check(!tmp("a") && !mk("a/x") && !change("a",shared) && !alias("a","b"));
    check(!tmp("a/x") && !mk("a/x/file"));
    long d=fd("b/x");
    check(d>=0 && um("a/x",0)==-16 && exists("a/x/file") && exists("b/x/file"));
    check(!um("a/x",2) && !exists("a/x/file") && !exists("b/x/file"));
    check(call(56,d,"file",0)>=0);
    closefd(d);
    return 0;
}
static int direction(void){
    check(!tmp("a") && !mk("a/x") && !change("a",shared) && !alias("a","b"));
    check(!change("b",slave) && !tmp("b/x") && !mk("b/x/local"));
    check(!exists("a/x/local") && !um("b/x",0));
    check(!tmp("a/x") && !mk("a/x/down") && exists("b/x/down"));
    check(!um("b/x",0) && exists("a/x/down") && !um("a/x",0));
    check(!attr("b",0,0,private) && !tmp("a/x") && !mk("a/x/d") && !exists("b/x/d"));
    return 0;
}
static int chain(void){
    check(!tmp("a") && !mk("a/x") && !attr("a",0,0,shared) && !alias("a","b"));
    check(!attr("b",0,0,slave) && !change("b",shared) && !alias("b","c"));
    check(!tmp("a/x") && !mk("a/x/y") && exists("b/x/y") && exists("c/x/y"));
    check(!tmp("c/x/y") && !mk("c/x/y/z") && exists("b/x/y/z") && !exists("a/x/y/z"));
    check(!um("b/x/y",0) && !exists("c/x/y/z"));
    check(!um("a/x",0) && !exists("b/x/y") && !exists("c/x/y"));
    check(!change("a",private) && !tmp("b/x") && !mk("b/x/v"));
    check(!exists("a/x/v") && exists("c/x/v"));
    return 0;
}
static int subtree(void){
    check(!tmp("a") && !mk("a/x") && !mk("a/x/d") && !mk("a/y"));
    check(!change("a",shared) && !alias("a/x","b"));
    check(!tmp("a/y") && !mk("a/y/out") && !exists("b/out"));
    check(!tmp("b/d") && !mk("b/d/in") && exists("a/x/d/in"));
    check(!um("a/x/d",0) && !exists("b/d/in"));
    return 0;
}
static int prune(void){
    check(!tmp("a") && !mk("a/x") && !tmp("a/x") && !mk("a/x/hidden"));
    check(!change("a/x",unbindable) && alias("a/x","b")==-22 && tree("a/x",0)==-22);
    check(!mount("a","b",0,bind|rec) && !exists("b/x/hidden") && exists("a/x/hidden"));
    long copy=tree("a",0x8000);
    check(copy>=0 && !attach(copy,"c") && !exists("c/x/hidden"));
    closefd(copy);
    check(!attr("a/x",0,0,shared) && !alias("a/x","d") && exists("d/hidden"));
    return 0;
}
static int recursive(void){
    check(!tmp("a") && !mk("a/x") && !tmp("a/x") && !mk("a/x/y"));
    check(!change("a",shared|rec) && !mount("a","b",0,bind|rec));
    check(!tmp("a/x/y") && !mk("a/x/y/z") && exists("b/x/y/z"));
    check(!um("b/x/y",0) && !exists("a/x/y/z"));
    check(!attr("b",0x8000,0,private) && !tmp("a/x/y"));
    check(!mk("a/x/y/new") && !exists("b/x/y/new"));
    return 0;
}
static int rollback(void){
    check(!tmp("a") && !mk("a/x") && !change("a",shared) && !alias("a","b"));
    long file=four(56,cwd,"a/writer",0xc2,0600);
    check(file>=0 && attr("a",0,1,private)==-16);
    closefd(file);
    check(!mk("a/writable") && !tmp("a/x") && !mk("a/x/y") && exists("b/x/y"));
    check(!um("b/x",0) && !attr("a",0,1,private) && mk("a/no")==-30);
    check(!tmp("b/x") && !mk("b/x/local") && !exists("a/x/local"));
    return 0;
}
static int moves(void){
    check(!tmp("a") && !mk("a/x") && !change("a",shared) && !alias("a","b"));
    check(!tmp("c") && !mk("c/marker"));
    long copy=tree("c",0);
    check(copy>=0 && !attach(copy,"a/x") && exists("b/x/marker"));
    closefd(copy);
    check(mount("a/x","d",0,8192)==-22 && !um("a/x",0));
    check(!mount("c","b/x",0,8192) && !exists("c/marker") && exists("a/x/marker"));
    check(!um("a/x",0) && !exists("b/x/marker"));
    return 0;
}
static int stack(void){
    check(!tmp("a") && !mk("a/x") && !change("a",shared) && !alias("a","b"));
    check(!change("b",slave) && !tmp("b/x") && !mk("b/x/local"));
    check(!tmp("a/x") && !mk("a/x/lower") && exists("b/x/local") && !exists("b/x/lower"));
    check(!um("a/x",0) && exists("b/x/local"));
    check(!tmp("a/x") && !mk("a/x/top") && !um("b/x",0));
    check(exists("b/x/top") && !um("a/x",0) && !exists("b/x/top"));
    return 0;
}
static int nested(void){
    check(!tmp("a") && !mk("a/x") && !change("a",shared) && !alias("a","b"));
    check(!tmp("a/x") && !mk("a/x/y") && !tmp("b/x/y") && !mk("b/x/y/z"));
    check(!um("a/x",2) && !exists("b/x/y") && !exists("a/x/y"));
    return 0;
}
static int errors(void){
    check(!tmp("a") && !mk("a/x"));
    check(mount(-1,"a",0,shared)==-14 && mount(0,"a",-1,shared)==-14);
    check(change("a/x",shared)==-22 && change("a",shared|slave)==-22);
    check(change("a",shared|1)==-22 && attr("a",0,0,private|slave)==-22);
    check(!change("a",shared) && !change("a",slave) && !alias("a","b"));
    check(!tmp("b/x") && !mk("b/x/local") && !exists("a/x/local"));
    return 0;
}
static int inherited(void){
    check(!tmp("a") && !mk("a/x") && !change("a",shared) && !alias("a","b"));
    long pid=six(220,17,0,0,0,0,0);
    if(!pid) return tmp("a/x") || mk("a/x/child");
    check(!later() && reap(pid) && exists("b/x/child"));
    return 0;
}
static int transfer(void){
    check(!tmp("a") && !mk("a/x") && !change("a",shared) && !alias("a","b"));
    check(!tmp("c") && !mk("c/y") && !tmp("c/y") && !mk("c/y/z"));
    long copy=tree("c",0x8000);
    check(copy>=0 && !attach(copy,"a/x") && exists("b/x/y/z"));
    closefd(copy);
    check(!tmp("b/x/y/z") && !mk("b/x/y/z/d") && exists("a/x/y/z/d"));
    check(!exists("c/y/z/d") && !um("a/x",2) && !exists("b/x/y"));
    return 0;
}
static int retain(void){
    check(!tmp("a") && !mk("a/x") && !change("a",shared) && !alias("a","b"));
    check(!tmp("a/x") && !mk("a/x/d") && !change("b/x",private));
    check(!tmp("b/x/d") && !mk("b/x/d/leaf") && !um("a/x",0));
    check(exists("b/x/d/leaf") && !exists("a/x/d"));
    check(!um("b/x",2) && !exists("b/x/d"));
    return 0;
}
static int reparent(void){
    check(!tmp("a") && !mk("a/x") && !change("a",shared) && !alias("a","b"));
    check(!change("b",slave) && !change("b",shared) && !alias("b","c"));
    check(!change("c",slave) && !um("b",0));
    check(!tmp("a/x") && !mk("a/x/file") && exists("c/x/file"));
    check(!um("a/x",0) && !exists("c/x/file"));
    check(!tmp("c/x") && !mk("c/x/oneway") && !exists("a/x/oneway"));
    return 0;
}
static int detached(void){
    check(!tmp("a") && !mk("a/x") && !change("a",shared));
    long copy=tree("a",0);
    check(copy>=0 && !tmp("a/x") && !mk("a/x/v") && !attach(copy,"b"));
    closefd(copy);
    check(!exists("b/x/v") && !um("a/x",0));
    check(!tmp("a/x") && !mk("a/x/new") && exists("b/x/new"));
    return 0;
}
// Guest-only root and fixed table capacity.
static int root(void){
    check(!tmp("a") && !mk("a/x") && !change("/",rec|shared));
    check(!alias("a","b") && !tmp("b/x") && !mk("b/x/z") && exists("a/x/z"));
    check(!attr("/",0x8000,0,private) && !um("b/x",0) && exists("a/x/z"));
    check(!change("/",shared) && !tmp("c") && !mk("c/x") && !alias("c","d"));
    check(!tmp("d/x") && !mk("d/x/z") && exists("c/x/z"));
    return 0;
}
static int capacity(void){
    check(!tmp("a") && !mk("a/x") && !mk("a/x/original") && !change("a",shared));
    check(!alias("a","b") && !alias("a","c"));
    int limit=call(56,cwd,"/proc/sys/fs/mount-max",1);
    // Three implicit mounts, three peers, 128 overmounts, two free.
    check(limit>=0 && call(64,limit,"136",3)==3);
    for(int i=0;i<128;i++)check(!tmp("d"));
    for(int i=0;i<50;i++)check(tmp("a/x")==-28 && exists("a/x/original") && exists("b/x/original") && exists("c/x/original"));
    check(!um("d",0) && !tmp("b/x") && !mk("b/x/ok") && exists("a/x/ok") && exists("c/x/ok"));
    return 0;
}
// Only the Guest systemd fixture supplies these mountpoints. Do not set
// propagation here. A private root must fail this check.
static int service(void){
    check(!tmp("/probe-a") && !mk("/probe-a/x") && !alias("/probe-a","/probe-b"));
    check(!tmp("/probe-a/x") && !mk("/probe-a/x/marker") && exists("/probe-b/x/marker"));
    check(!um("/probe-b/x",0) && !exists("/probe-a/x/marker"));
    check(!um("/probe-a",0) && !um("/probe-b",0));
    return 0;
}
#define newns 0x20000
#define spawn(flags) six(220,(flags)|17,0,0,0,0,0)
static int isolated(void){
    check(!tmp("a") && !mk("a/x") && !mk("a/x/lower"));
    long d=fd("a/x");
    check(d>=0 && !call(49,"a",0,0));
    long child=spawn(newns);
    if(!child){
        check(!mk("data") && !tmp("x") && !mk("x/upper") && !exists("x/lower"));
        long old=call(56,d,"lower",0);
        check(old>=0);
        closefd(old);
        long other=spawn(0);
        if(!other){
            check(exists("x/upper") && !mk("x/inside"));
            return 0;
        }
        check(reap(other) && exists("x/inside"));
        return 0;
    }
    check(reap(child) && exists("data") && exists("x/lower") && !exists("x/upper"));
    closefd(d);
    return 0;
}
static int credentials(void){
    check(!tmp("a") && !tmp("b") && !mk("a/x") && !mk("b/y"));
    check(!change("a",shared) && !change("b",shared));
    long child=spawn(newns);
    if(!child){
        check(!change("a",slave|rec) && !tmp("a/x") && !mk("a/x/key"));
        check(!change("a/x",bind|32|1) && !mount("a/x","b/y",0,8192));
        check(!exists("a/x/key") && exists("b/y/key"));
        return 0;
    }
    check(reap(child) && !exists("a/x/key") && exists("b/y/key"));
    check(mk("b/y/no")==-30 && !um("b/y",0) && !exists("b/y/key"));
    return 0;
}
static int split3(void){
    word a[11]={newns,0,0,0,17};
    check(spawn(newns|512)==-22);
    a[0]|=512;
    check(call(435,a,88,0)==-22);
    a[0]=newns;
    check(!tmp("a") && !mk("a/x"));
    long child=call(435,a,88,0);
    if(!child){
        check(!um("a",0) && !exists("a/x"));
        return 0;
    }
    check(reap(child) && exists("a/x"));
    check(!call(146,65534,65534,65534));
    check(spawn(newns)==-1 && call(435,a,88,0)==-1);
    return 0;
}
static int disposal(void){
    check(!tmp("a") && !mk("a/x"));
    for(int i=0;i<40;i++){
        long child=spawn(newns);
        if(!child){
            check(!tmp("a/x") && !mk("a/x/gone"));
            return 0;
        }
        check(reap(child) && !exists("a/x/gone"));
    }
    // A large namespace copy does not consume the parent's quota.
    for(int i=0;i<96;i++)check(!tmp("d"));
    int limit=call(56,cwd,"/proc/sys/fs/mount-max",1);
    check(limit>=0 && call(64,limit,"101",3)==3);
    int tid=-1;
    long child=six(220,newns|0x100011,0,&tid,0,0,0);
    if(!child){
        check(!tmp("b") && tmp("c")==-28 && !um("d",0) && !tmp("c"));
        return 0;
    }
    check(child>0 && tid==child && reap(child));
    check(!tmp("b") && tmp("c")==-28 && !um("b",0));
    return 0;
}
static int rootspace(void){
    check(!change("/",shared|rec));
    long child=spawn(newns);
    if(!child){
        check(!tmp("a") && !mk("a/shared"));
        check(!change("/",private|rec) && !tmp("b") && !mk("b/private"));
        return 0;
    }
    check(reap(child) && exists("a/shared") && !exists("b/private"));
    return 0;
}
static int terminals(void){
    check(!six(40,"devpts","a","devpts",0,"newinstance,ptmxmode=0666",0));
    long master=call(56,cwd,"a/ptmx",258);
    int lock=0;
    check(master>=0 && !call(29,master,0x40045431,&lock));
    long child=spawn(newns);
    if(!child){
        check(exists("a/0") && !alias("a","b"));
        long slavefd=call(56,cwd,"b/0",258);
        check(slavefd>=0 && !call(52,slavefd,0620,0));
        closefd(slavefd);
        return 0;
    }
    check(reap(child) && exists("a/0") && !exists("b/0"));
    closefd(master);
    check(!exists("a/0"));
    return 0;
}
#define split(flags) call(97,flags,0,0)
static int unshare(void){
    check(!split(0) && !split(0x10900) && split(1)==-22);
    check(!tmp("a") && !mk("a/x") && !mk("a/x/under"));
    long child=spawn(0);
    if(!child){
        check(!split(newns|512|1024) && !tmp("a/x") && !mk("a/x/over"));
        check(!exists("a/x/under"));
        check(!call(146,65534,65534,65534) && split(newns)==-1);
        return 0;
    }
    check(reap(child) && exists("a/x/under") && !exists("a/x/over"));
    return 0;
}
static char thread_stack[16384] __attribute__((aligned(16)));
static int joined;
static long held;
extern long thread(word,void *,word,word,int *);
asm(".global thread\nthread:\n mov x8,#220\n svc 0\n cbnz x0,1f\n b peer\n1: ret\n");
__attribute__((used,noreturn)) static void peer(void){
    if(split(0x10000)!=-22 || split(newns|1024) || call(57,held,0,0) ||
        call(49,"a",0,0) || tmp("x") || mk("x/hidden") || mk("visible") ||
        call(166,0077,0,0)!=0022)call(94,212,0,0);
    call(93,0,0,0);
    __builtin_unreachable();
}
static int task(void){
    call(166,0022,0,0);
    check(!tmp("a") && !mk("a/x"));
    held=fd("a");
    joined=1;
    check(held>=0 && thread(0x210f00,thread_stack+sizeof thread_stack,0,0,&joined)>0);
    for(int i=0;i<150 && __atomic_load_n(&joined,__ATOMIC_ACQUIRE);i++)later();
    check(!joined && exists("a/visible") && !exists("a/x/hidden"));
    check(call(166,0022,0,0)==0022);
    closefd(held);
    return 0;
}
static int changed(int d){
    struct duration zero={0};
    struct pollfd p={d,2,0};
    return six(73,&p,1,&zero,0,8,0)==1 && (p.ready&2);
}
static int events(void){
    check(!tmp("a") && !mk("a/x") && !change("a",shared));
    int d=fd("/proc/self/mountinfo");
    check(d>=0 && !changed(d));
    long child=spawn(newns);
    if(!child){
        check(!tmp("b") && !changed(d) && !tmp("a/x") && !mk("a/x/propagated"));
        return 0;
    }
    check(reap(child) && changed(d) && !changed(d) && exists("a/x/propagated"));
    return 0;
}
extern char *strstr(const char *,const char *);
static int includes(int d,const char *key){
    static char data[16384];
    long n=call(63,d,data,sizeof(data)-1);
    if(n<0)return -1;
    data[n]=0;
    return !!strstr(data,key);
}
static int snapshot(void){
    int old=fd("/proc/self/mountinfo");
    check(old>=0 && !split(newns) && !tmp("a"));
    int now=fd("/proc/self/mountinfo");
    check(includes(old," /a ")==0 && includes(now," /a ")==1);
    closefd(old);
    closefd(now);
    long child=spawn(newns);
    if(!child){
        check(!tmp("b"));
        int d=fd("/proc/1/mountinfo");
        check(d>=0 && includes(d," /b ")==0);
        return 0;
    }
    check(reap(child));
    return 0;
}
int main(int argc,char **argv){
    if(argc!=2)return 253;
    switch(argv[1][0]){
        case 'p':return peers();
        case 'b':return busy();
        case 'd':return direction();
        case 'c':return chain();
        case 's':return subtree();
        case 'u':return prune();
        case 'r':return recursive();
        case 'a':return rollback();
        case 'm':return moves();
        case 't':return stack();
        case 'n':return nested();
        case 'e':return errors();
        case 'i':return inherited();
        case 'v':return transfer();
        case 'l':return retain();
        case 'h':return reparent();
        case 'o':return detached();
        case 'U':return unshare();
        case 'T':return task();
        case 'E':return events();
        case 'S':return snapshot();
        case 'x':return isolated();
        case 'y':return credentials();
        case 'z':return split3();
        case 'w':return disposal();
        case 'j':return rootspace();
        case 'k':return terminals();
        case 'P':return service();
        case 'g':return root();
        case 'f':return capacity();
    }
    return 252;
}
