// SPDX-License-Identifier: GPL-3.0-or-later
// All targets are relative to the caller's private scratch directory.
#include "arm_probe.h"
#define cwd -100
#define empty 0x1000
#define rec 0x8000
#define pathonly 0x200000
#define fs(k,f) call(430,k,f,0)
#define conf(c,n,k,v) six(431,c,n,k,v,0,0)
#define set(c,k,v) conf(c,1,k,v)
#define create(c) conf(c,6,0,0)
#define build(c,f,a) call(432,c,f,a)
#define tree(d,p,f) call(428,d,p,f)
#define pick(d,p,f) call(433,d,p,f)
#define move(d,p,t,q,f) six(429,d,p,t,q,f,0)
#define attach(d,p) move(d,"",cwd,p,4)
#define unmount(p,f) call(39,p,f,0)
#define open(d,p,f) four(56,d,p,f,0644)
#define attr(d,p,f,a,n) six(442,d,p,f,a,n,0)
#define flags(d,a) attr(d,"",empty,a,32)
#define info(d) call(44,d,stats,0)
#define mk(d,p) call(34,d,p,0755)
// Linux amd64 puts st_nlink before st_mode. Keep space for the entire
// fstat output even in checks that compare only device and inode.
#ifdef __x86_64__
typedef word stat_record[18];
enum { mode_word=3 };
#else
typedef word stat_record[16];
enum { mode_word=2 };
#endif
static word stats[16];
static char buf[24];

static long make(const char *type){
    long c=fs(type,1);
    if(c<0)return c;
    long r=create(c);
    if(!r)r=build(c,1,2);
    call(57,c,0,0);
    return r;
}
static int lifecycle(void){
    long c=fs("tmpfs",1);
    check(c>=0 && call(25,c,1,0)==1);
    long a=call(23,c,0,0);
    check(a>=0 && call(25,a,1,0)==0);
    check(!set(a,"source","fixture") && !set(c,"mode","0710"));
    check(!set(a,"size","16k") && !set(c,"nr_blocks","2") && !create(a));
    closefd(a);
    long t=build(c,1,14);
    check(t>=0 && call(25,t,1,0)==1 && (call(25,t,3,0)&pathonly));
    closefd(c);
    check(!info(t) && stats[0]==0x1021994 && stats[2]==2 && (stats[10]&14)==14);
    stat_record node;
    check(!call(80,t,node,0) && (node[mode_word]&0777)==0710);
    check(open(cwd,"a/data",0)==-2);
    long x=open(t,"data",0xc2);
    check(x>=0 && call(64,x,"data",4)==4 && !call(80,x,node,0));
    check(attach(t,"absent")==-2 && !attach(t,"a"));
    long y=open(cwd,"a/data",0);
    check(y>=0 && call(63,y,buf,4)==4 && buf[0]=='d' && buf[3]=='a');
    stat_record after;
    check(!call(80,y,after,0) && after[0]==node[0] && after[1]==node[1]);
    closefd(x);closefd(y);closefd(t);
    check(!unmount("a",0) && open(cwd,"a/data",0)==-2);
    return 0;
}
static int moves(void){
    long a=make("tmpfs"),b=make("tmpfs");
    check(a>=0 && b>=0 && !mk(a,"sub"));
    check(!move(b,"",a,"sub",4) && !mk(b,"inner"));
    check(!attach(a,"a") && open(cwd,"a/sub/inner",0)>=0);
    check(move(cwd,"a",cwd,"a/sub/inner",0)==-40);
    check(!move(cwd,"a",cwd,"b",0));
    check(open(cwd,"a/sub",0)==-2 && open(cwd,"b/sub/inner",0)>=0);
    check(!call(50,b,0,0) && call(17,buf,sizeof(buf),0)==7);
    check(buf[0]=='/' && buf[1]=='b' && buf[2]=='/');
    return 0;
}
static int change(void){
    long t=make("tmpfs");
    check(t>=0 && !attach(t,"a") && !mk(t,"sub"));
    long d=tree(cwd,"a",CE);
    check(d>=0 && call(25,d,1,0)==1);
    word a[5]={1|4|8|0x10,0x70,0,0,0};
    check(!flags(d,a) && !info(t) && (stats[10]&(1|4|8|1024))==(1|4|8|1024));
    check(mk(t,"bad")==-30 && mk(cwd,"a/bad")==-30);
    a[0]=0;a[1]=1|0x70;
    check(!attr(cwd,"a",0,a,32) && !mk(t,"good"));
    check(!info(d) && (stats[10]&4097)==4096);
    a[0]=0x10;a[1]=0;
    check(flags(d,a)==-22);
    a[0]=1;a[4]=1;
    check(attr(d,"",empty,a,40)==-7 && attr(d,"",empty,a,31)==-22);
    check(attr(d,"",empty,1,32)==-14 && !mk(t,"still"));
    return 0;
}
static int recursive(void){
    long a=make("tmpfs"),b=make("tmpfs");
    check(a>=0 && b>=0 && !attach(a,"a") && !mk(a,"sub") && !attach(b,"a/sub"));
    word r[4]={1,0,0,0};
    long f=open(b,"file",0xc2);
    check(f>=0 && !call(46,f,4096,0));
    check(attr(a,"",empty|rec,r,32)==-16 && !mk(a,"no-change") && !mk(b,"no-change"));
    long p=six(222,0,4096,3,1,f,0);
    check(p>0);
    closefd(f);
    check(attr(a,"",empty|rec,r,32)==-16 && !mk(a,"ok") && !mk(b,"ok"));
    check(!call(215,p,4096,0) && !attr(a,"",empty|rec,r,32));
    check(mk(a,"no")==-30 && mk(b,"no")==-30);
    r[0]=0;r[1]=1;
    check(!flags(a,r) && !mk(a,"ok2") && mk(b,"no2")==-30);
    return 0;
}
static int contexts(void){
    long c=fs("tmpfs",0);
    check(c>=0 && !set(c,"size","8k") && !create(c));
    long t=build(c,0,0);
    check(t>=0 && !attach(t,"a"));
    long p=pick(cwd,"a",1);
    check(p>=0 && call(25,p,1,0)==1 && !set(p,"size","16k"));
    check(!conf(p,7,0,0) && !info(t) && stats[2]==4);
    long q=pick(t,"",8);
    check(q>=0 && !set(q,"nr_inodes","100") && !conf(q,7,0,0));
    check(!info(t) && stats[2]==4 && stats[5]==100);
    closefd(q);closefd(c);closefd(t);
    check(!unmount("a",0));
    closefd(p);
    return 0;
}
static int exhaustion(void){
    long c=fs("tmpfs",0);
    check(c>=0 && !create(c));
    word lim[2],before[2];
    check(!four(261,0,7,0,before));
    lim[0]=c+1;lim[1]=before[1];
    check(!four(261,0,7,lim,0) && build(c,0,0)==-24);
    check(!four(261,0,7,before,0));
    check(build(c,0,0)==-16);
    closefd(c);
    long t=make("tmpfs");
    check(t>=0 && !mk(t,"works") && !attach(t,"a"));
    return 0;
}
static int invalid(void){
    check(fs("trames-no-fs",0)==-19 && fs("tmpfs",2)==-22);
    check(fs(1,0)==-14 && create(-1)==-22 && create(98765)==-9);
    long c=fs("tmpfs",0);
    check(c>=0 && build(c,0,0)==-22 && set(c,"mode","8")==-22);
    check(set(c,"unknown","1")==-22 && conf(c,6,"x",0)==-22 && set(c,1,"v")==-14);
    check(!set(c,"size","8k") && !create(c) && create(c)==-16);
    check(build(c,2,0)==-22 && build(c,0,0x30)==-22);
    long t=build(c,0,0);
    check(t>=0 && build(c,0,0)==-16);
    check(tree(t,"",rec|empty)==-22 && tree(t,"",0)==-2 && pick(t,"",16)==-22);
    check(move(t,"",cwd,"a",0x8000)==-22 && !attach(t,"a"));
    return 0;
}
static int clone_view(void){
    long s=make("sysfs");
    check(s>=0 && !attach(s,"a"));
    long t=tree(cwd,"a/devices/system/cpu",CE|1);
    check(t>=0 && call(25,t,1,0)==1 && !attach(t,"b"));
    closefd(s);
    check(!unmount("a",0));
    long x=open(cwd,"b/online",0);
    check(x>=0 && call(63,x,buf,sizeof(buf))>0 && buf[0]=='0');
    return 0;
}
static int inherited(void){
    long c=fs("tmpfs",0);
    check(c>=0 && !set(c,"mode","0751"));
    long pid=six(220,17,0,0,0,0,0);
    if(!pid){
        check(!later() && !set(c,"size","32k") && !create(c));
        return 0;
    }
    check(reap(pid));
    long t=build(c,0,0);
    check(t>=0 && !info(t) && stats[2]==8 && !attach(t,"a"));
    return 0;
}
static int tty(void){
    long c=fs("devpts",0);
    check(c>=0 && !conf(c,0,"newinstance",0) && !set(c,"ptmxmode","666") && !set(c,"max","1"));
    check(!create(c));
    long t=build(c,0,2);
    check(t>=0);
    long m=open(t,"ptmx",0x102);
    check(m>=0 && !attach(t,"a") && open(cwd,"a/ptmx",0x102)==-28);
    int value=0;
    check(!call(29,m,0x40045431,&value) && open(cwd,"a/0",0x102)>=0);
    return 0;
}
static int release(void){
    for(int i=0;i<80;i++){
        long t=make("tmpfs");
        check(t>=0 && !mk(t,"new"));
        closefd(t);
    }
    long t=make("tmpfs");
    check(t>=0 && !attach(t,"a") && !unmount("a",2));
    check(!mk(t,"private") && open(cwd,"a/private",0)==-2);
    check(attach(t,"b")==-22);
    return 0;
}
static int aliases(void){
    long a=make("tmpfs");
    check(a>=0 && !attach(a,"a") && !mk(a,"dir"));
    long x=open(a,"dir/x",0xc2);
    check(x>=0 && !call(46,x,4096,0));
    long b=tree(a,"dir",1|CE);
    check(b>=0 && !attach(b,"b"));
    word how[3]={0,0,1}; // NO_XDEV compares attachments, not device numbers.
    check(four(437,cwd,"b/x",how,24)==-18);
    check(four(437,b,"..",how,24)==-18);
    int local=four(437,b,"x",how,24);
    check(local>=0);
    closefd(local);
    long y=open(b,"x",2);
    stat_record first,second;
    check(y>=0 && !call(80,x,first,0) && !call(80,y,second,0));
    check(first[0]==second[0] && first[1]==second[1]);
    long p=six(222,0,4096,3,1,x,0);
    long q=six(222,0,4096,3,1,y,0);
    check(p>0 && q>0);
    *(volatile char*)p='M';
    check(*(volatile char*)q=='M' && call(63,y,buf,1)==1 && buf[0]=='M');
    check(!call(215,p,4096,0) && !call(215,q,4096,0));
    closefd(y);
    word attrset[4]={1,0,0,0};
    check(!flags(b,attrset) && open(b,"x",2)==-30);
    check(call(64,x,"N",1)==1 && !info(a) && !(stats[10]&1));
    attrset[0]=0;attrset[1]=1;
    check(!flags(b,attrset) && !four(38,b,"x",b,"y"));
    check(open(a,"dir/x",0)==-2);
    y=open(a,"dir/y",0);
    check(y>=0 && call(63,y,buf,1)==1 && buf[0]=='N');
    closefd(y);closefd(x);closefd(a);
    check(!unmount("a",0));
    check(!mk(b,"dir") && !call(35,b,"y",0) && open(b,"y",0)==-2);
    long again=make("tmpfs");
    check(again>=0 && !attach(again,"a") && open(again,"dir",0)==-2);
    check(open(b,"dir",0)>=0);
    return 0;
}
static int subtree(void){
    long a=make("tmpfs"),b=make("tmpfs");
    check(a>=0 && b>=0 && !attach(a,"a") && !mk(a,"d") && !attach(b,"a/d") && !mk(b,"visible"));
    long one=tree(a,"",1|empty);
    check(one>=0 && open(one,"d/visible",0)==-2);
    long all=tree(a,"",rec|empty|1);
    check(all>=0 && open(all,"d/visible",0)>=0 && !attach(all,"b"));
    check(!mk(b,"new") && open(cwd,"b/d/new",0)>=0);
    check(!unmount("a",2) && open(cwd,"b/d/visible",0)>=0);
    return 0;
}
static int reconfigure(void){
    long a=make("tmpfs");
    check(a>=0 && !attach(a,"a") && !six(40,"a","b",0,4096,0,0));
    long b=tree(cwd,"b",0),c=pick(a,"",8);
    check(b>=0 && c>=0 && !set(c,"size","64k") && !conf(c,7,0,0));
    check(!info(b) && stats[2]==16 && !info(a) && stats[2]==16);
    long f=open(b,"f",0xc2);
    check(f>=0 && !conf(c,0,"ro",0) && conf(c,7,0,0)==-16);
    closefd(f);
    check(conf(c,7,0,0)==-16 && conf(c,0,"ro",0)==-16);
    closefd(c);
    c=pick(a,"",8);
    check(c>=0 && !conf(c,0,"ro",0) && !conf(c,7,0,0));
    check(mk(a,"deny")==-30 && mk(b,"deny")==-30);
    check(!conf(c,0,"rw",0) && !conf(c,7,0,0) && !mk(b,"ok") && open(a,"ok",0)>=0);
    return 0;
}
int main(int argc,char **argv){
    if(argc!=2)return 253;
    switch(argv[1][0]){
        case 'l':return lifecycle();
        case 'm':return moves();
        case 'a':return change();
        case 'r':return recursive();
        case 'p':return contexts();
        case 'e':return exhaustion();
        case 'i':return invalid();
        case 'c':return clone_view();
        case 'f':return inherited();
        case 't':return tty();
        case 'd':return release();
        case 'v':return aliases();
        case 's':return subtree();
        case 'b':return reconfigure();
    }
    return 252;
}
