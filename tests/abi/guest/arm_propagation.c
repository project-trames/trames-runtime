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
    for(int i=0;i<27;i++)check(!tmp("d"));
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
        case 'P':return service();
        case 'g':return root();
        case 'f':return capacity();
    }
    return 252;
}
