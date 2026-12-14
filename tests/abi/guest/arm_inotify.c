// SPDX-License-Identifier: GPL-3.0-or-later
#include "arm_probe.h"
#define init(f) call(26,f,0,0)
#define add(f,p,m) call(27,f,p,m)
#define remove(f,w) call(28,f,w,0)
#define read(f,p,n) call(63,f,p,n)
#define write(f,p,n) call(64,f,p,n)
#define open(p,f) four(56,-100,p,f,0600)
#define fresh 0xc2
#define unlink(p) call(35,-100,p,0)
#define rename(p,q) four(38,-100,p,-100,q)
#define chmod(p,m) call(53,-100,p,m)
#define link(p,q) six(37,-100,p,-100,q,0,0)
#define dup(f) call(23,f,0,0)
#define access 1
#define modify 2
#define attrib 4
#define written 8
#define closed 16
#define opened 32
#define from 64
#define to 128
#define created 256
#define deleted 512
#define gone 1024
#define moved 2048
#define all 4095
#define ignored 0x8000
#define dir 0x40000000
#define once 0x80000000
struct record { int wd; unsigned mask,cookie,len; char name[]; };
static unsigned char data[4096] __attribute__((aligned(16)));
static int available(long fd){
    int count;
    return call(29,fd,0x541b,&count) ? -1 : count;
}
static int matches(const struct record *e,long wd,unsigned mask,const char *name){
    if(e->wd!=wd || e->mask!=mask) return 0;
    if(!(mask&(from|to)) && e->cookie) return 0;
    if(!name) return !e->len;
    unsigned n=0;
    while(name[n]) {
        if(n>=e->len || e->name[n]!=name[n])return 0;
        n++;
    }
    if(e->len!=(n+16)/16*16)return 0;
    while(n<e->len) if(e->name[n++])return 0;
    return 1;
}
static unsigned cookie;
static int next(long fd,long wd,unsigned mask,const char *name){
    long n=name?32:16;
    struct record *e=(void *)data;
    if(read(fd,e,n)!=n || !matches(e,wd,mask,name))return 0;
    if(mask&from) {cookie=e->cookie;return !!cookie;}
    return !(mask&to) || (cookie && e->cookie==cookie);
}
#define empty(f) check(available(f)==0 && read(f,data,128)==-11)
static int errors(void){
    check(init(1)==-22);
    long f=init(NB|CE),s=open("sample",0);
    check(f>=0 && s>=0 && call(25,f,1,0)==1 && call(25,f,3,0)==NB);
    check(add(-1,"sample",1)==-9 && add(s,"sample",1)==-22);
    check(add(f,0,1)==-14 && add(f,"",1)==-2 && add(f,"missing",1)==-2);
    check(add(f,"sample",0)==-22 && add(f,"sample",0x1001)==-22);
    check(add(f,"sample",0x30000001)==-22 && add(f,"sample",0x1000001)==-20);
    check(remove(f,-1)==-22 && remove(s,1)==-22 && remove(-1,1)==-9);
    check(write(f,"x",1)==-9 && call(62,f,44,0)==0);
    check(call(29,f,0x541b,0)==-14 && call(29,f,0x5411,data)==-25);
    long w=add(f,"sample",dir|0x4000|access);
    check(w>0 && add(f,"sample",0x10000001)==-17);
    check(read(s,data,1)==1 && available(f)==16);
    check(read(f,data,15)==-22 && available(f)==16);
    check(next(f,w,access,0) && !remove(f,w) && next(f,w,ignored,0));
    empty(f);
    return 0;
}
static int lifetime(void){
    long f=init(NB), d=add(f,"tmp",all);
    long a=open("tmp/a",fresh);
    check(d>0 && a>=0 && next(f,d,created,"a") && next(f,d,opened,"a"));
    long w=add(f,"tmp/a",all),alias=dup(a);
    check(w>0 && alias>=0 && write(a,"x",1)==1);
    check(next(f,d,modify,"a") && next(f,w,modify,0));
    check(four(67,a,data,1,0)==1 && next(f,d,access,"a") && next(f,w,access,0));
    check(!chmod("tmp/a",0644) && next(f,d,attrib,"a") && next(f,w,attrib,0));
    long t=open("tmp/a",0x201);
    check(t>=0 && next(f,d,opened,"a") && next(f,w,opened,0));
    check(next(f,d,modify,"a") && next(f,w,modify,0));
    closefd(t);
    check(next(f,d,written,"a") && next(f,w,written,0));
    check(!link("tmp/a","tmp/b") && next(f,w,attrib,0) && next(f,d,created,"b"));
    check(add(f,"tmp/b",all)==w && !rename("tmp/a","tmp/c"));
    check(next(f,d,from,"a") && next(f,d,to,"c") && next(f,w,moved,0));
    check(!unlink("tmp/b") && next(f,w,attrib,0) && next(f,d,deleted,"b"));
    check(!unlink("tmp/c") && next(f,w,attrib,0) && next(f,d,deleted,"c"));
    closefd(a);
    empty(f);
    check(write(alias,"z",1)==1 && next(f,d,modify,"c") && next(f,w,modify,0));
    closefd(alias);
    check(next(f,d,written,"c") && next(f,w,written,0));
    check(next(f,w,gone,0) && next(f,w,ignored,0) && remove(f,w)==-22);
    empty(f);
    return 0;
}
static int directories(void){
    long f=init(NB),d=add(f,"tmp",all|0x1000000);
    check(!call(34,-100,"tmp/d",0700) && next(f,d,created|dir,"d"));
    long w=add(f,"tmp/d",all);
    check(w>0 && !rename("tmp/d","tmp/e"));
    check(next(f,d,from|dir,"d") && next(f,d,to|dir,"e") && next(f,w,moved,0));
    check(!call(35,-100,"tmp/e",0x200));
    check(next(f,w,gone,0) && next(f,w,ignored,0) && next(f,d,deleted|dir,"e"));
    empty(f);
    return 0;
}
static int masks(void){
    long f=init(NB),copy=dup(f), w=add(f,"sample",opened);
    check(w>0 && add(copy,"sample",closed|0x20000000)==w);
    closefd(f);
    long a=open("sample",0);
    check(a>=0 && next(copy,w,opened,0));
    closefd(a);
    check(next(copy,w,closed,0));
    check(add(copy,"sample",once|opened)==w);
    a=open("sample",0);
    check(a>=0 && next(copy,w,opened,0) && next(copy,w,ignored,0));
    check(remove(copy,w)==-22);
    long b=add(copy,"sample",access);
    check(b>w && read(a,data,1)==1 && read(a,data,1)==1);
    check(available(copy)==16 && next(copy,b,access,0));
    closefd(a);
    empty(copy);
    return 0;
}
static int exclude(void){
    long f=init(NB),d=add(f,"tmp",0x4000000|written|modify|deleted);
    long a=open("tmp/ex",fresh);
    check(a>=0 && !unlink("tmp/ex") && next(f,d,deleted,"ex"));
    check(write(a,"z",1)==1);
    closefd(a);
    empty(f);
    return 0;
}
static int vector(void){
    long f=init(NB),d=add(f,"tmp",created|opened);
    long a=open("tmp/v",fresh);
    check(d>0 && a>=0 && available(f)==64);
    struct vector v[2]={{data,16},{data+64,64}};
    check(call(65,f,v,2)==-22 && available(f)==64);
    v[0].len=32;
    check(call(65,f,v,2)==64 && matches((void*)data,d,created,"v"));
    check(matches((void*)(data+64),d,opened,"v"));
    empty(f);
    closefd(a);
    check(!unlink("tmp/v"));
    return 0;
}
static int replacement(void){
    long a=open("tmp/one",fresh),b=open("tmp/two",fresh);
    check(a>=0 && b>=0);
    closefd(a);closefd(b);
    long f=init(NB),d=add(f,"tmp",all);
    a=add(f,"tmp/one",all); b=add(f,"tmp/two",all);
    check(a>0 && b>0 && !rename("tmp/one","tmp/two"));
    check(next(f,d,from,"one") && next(f,d,to,"two") && next(f,b,attrib,0));
    check(next(f,a,moved,0) && next(f,b,gone,0) && next(f,b,ignored,0));
    check(!unlink("tmp/two") && next(f,a,attrib,0));
    check(next(f,a,gone,0) && next(f,a,ignored,0) && next(f,d,deleted,"two"));
    empty(f);
    return 0;
}
static int wake(int how){
    long f=init(how?NB:0),d=add(f,"tmp",created),ep=call(20,0,0,0);
    struct event ev={0x80000001,123};
    check(f>=0 && d>0 && ep>=0 && !ctl(ep,1,f,&ev));
    long child=call(220,17,0,0);
    check(child>=0);
    if(!child){
        check(!later());
        long a=open("tmp/wake",fresh);
        check(a>=0);
        closefd(a);
        return 0;
    }
    if(how==1)check(wait(ep,&ev,1,2000)==1 && ev.data==123 && wait(ep,&ev,1,0)==0);
    if(how==2){
        struct pollfd p={f,1,0};
        struct duration t={2,0};
        check(six(73,&p,1,&t,0,8,0)==1 && p.ready==1);
    }
    check(next(f,d,created,"wake") && reap(child));
    check(!unlink("tmp/wake"));
    if(how==1){
        long a=open("tmp/edge",fresh);
        check(a>=0 && wait(ep,&ev,1,0)==1 && next(f,d,created,"edge"));
        closefd(a);
        check(!unlink("tmp/edge"));
    }
    return 0;
}
static int overflow(void){
    long f=init(NB),w=add(f,"sample",opened|closed);
    check(w>0);
    for(int i=0;i<8200;i++){
        long fd=open("sample",0);
        check(fd>=0);
        closefd(fd);
    }
    check(available(f)==16385*16);
    for(int i=0;i<64;i++)check(read(f,data,sizeof data)==sizeof data);
    check(next(f,-1,0x4000,0));
    empty(f);
    long fd=open("sample",0);
    check(fd>=0 && next(f,w,opened,0));
    closefd(fd);
    check(next(f,w,closed,0));
    return 0;
}
static int mapping(void){
    long fd=open("tmp/map",fresh);
    check(fd>=0 && !call(46,fd,8192,0));
    long p=six(222,0,8192,3,2,fd,0);
    check(p>0);
    long f=init(NB),w=add(f,"tmp/map",written|gone);
    check(w>0 && !unlink("tmp/map"));
    closefd(fd);
    empty(f);
    *(volatile char *)p=33;
    check(!call(215,p,4096,0));
    empty(f);
    check(!call(215,p+4096,4096,0));
    check(next(f,w,written,0) && next(f,w,gone,0) && next(f,w,ignored,0));
    empty(f);
    return 0;
}
static int cwd_watch(void){
    long here=open(".",0x200000);
    check(here>=0 && !call(34,-100,"tmp/cwd",0700));
    long f=init(NB),w=add(f,"tmp/cwd",all);
    check(w>0 && !call(49,"tmp/cwd",0,0));
    check(!call(35,here,"tmp/cwd",0x200));
    empty(f);
    check(!call(50,here,0,0));
    check(next(f,w,gone,0) && next(f,w,ignored,0));
    empty(f);
    return 0;
}
static int exchange(void){
    check(!call(34,-100,"tmp/other",0700));
    long a=open("tmp/first",fresh),b=open("tmp/other/second",fresh);
    check(a>=0 && b>=0);
    long f=init(NB),d=add(f,"tmp",all),e=add(f,"tmp/other",all);
    long x=add(f,"tmp/first",moved),y=add(f,"tmp/other/second",moved);
    check(d>0 && e>0 && x>0 && y>0);
    check(!six(276,-100,"tmp/first",-100,"tmp/other/second",2,0));
    check(next(f,d,from,"first") && next(f,e,to,"second") && next(f,x,moved,0));
    unsigned first=cookie;
    check(next(f,e,from,"second") && cookie!=first && next(f,d,to,"first") && next(f,y,moved,0));
    check(write(a,"x",1)==1 && next(f,e,modify,"second"));
    closefd(b);
    check(next(f,d,written,"first"));
    closefd(a);
    check(next(f,e,written,"second"));
    empty(f);
    closefd(f);
    check(!unlink("tmp/first") && !unlink("tmp/other/second") && !call(35,-100,"tmp/other",0x200));
    return 0;
}
static int descriptors(void){
    long f=init(0),w=add(f,"sample",opened);
    check(w>0 && !call(25,f,4,NB));
    empty(f);
    long child=call(220,17,0,0);
    check(child>=0);
    if(!child){
        check(!remove(f,w));
        return 0;
    }
    check(reap(child) && next(f,w,ignored,0));
    check(remove(f,w)==-22);
    long other=init(NB);
    check(add(other,"sample",opened)>0);
    check(call(24,other,f,0)==f);
    closefd(other);
    long input=open("sample",0);
    check(input>=0 && available(f)==16);
    check(!call(436,f,f,0) && remove(f,w)==-9);
    closefd(input);
    return 0;
}
static int execution(void){
    long f=init(NB|CE);
    long app=add(f,"/usr/bin/true",opened|access|closed);
    long ld=add(f,"/lib/ld-linux-aarch64.so.1",opened|access|closed);
    check(app>0 && ld>0);
    long child=call(220,17,0,0);
    check(child>=0);
    if(!child){
        const char *args[]={"/usr/bin/true",0};
        call(221,args[0],args,0);
        return 201;
    }
    check(reap(child));
    check(next(f,app,opened,0) && next(f,app,access,0));
    check(next(f,ld,opened,0) && next(f,ld,access,0));
    check(next(f,app,closed,0) && next(f,ld,closed,0));
    empty(f);
    return 0;
}
static int seed(void){
    long fd=open("tmp/disk",fresh);
    check(fd>=0 && write(fd,"x",1)==1 && !call(46,fd,16384,0));
    check(!link("tmp/disk","tmp/hard") && !call(36,"disk",-100,"tmp/sym"));
    return 0;
}
static int cold(void){
    long f=init(NB),w=add(f,"tmp/hard",attrib);
    check(w>0 && add(f,"tmp/sym",attrib)==w);
    long s=add(f,"tmp/sym",attrib|0x2000000);
    check(s>0 && s!=w);
    check(!chmod("tmp/disk",0600) && next(f,w,attrib,0));
    check(!six(54,-100,"tmp/sym",22,23,0x100,0) && next(f,s,attrib,0));
    check(!call(146,123,0,0) && add(f,"tmp/disk",all)==-13);
    empty(f);
    return 0;
}
static int rollback(void){
    long f=init(NB),d=add(f,"tmp",created|deleted|modify|attrib);
    check(d>0 && open("tmp/disk",fresh)==-17);
    check(call(45,"tmp/disk",65536,0)==-28 && unlink("tmp/absent")==-2);
    check(rename("tmp/absent","tmp/disk")==-2 && chmod("tmp/absent",0700)==-2);
    empty(f);
    return 0;
}
static int mapped(int fail){
    long fd=open("tmp/disk",0);
    long base=six(222,0,16384,3,2,fd,0);
    check(fd>=0 && base>0);
    struct record *out=(void*)(base+8192-8);
    long f=init(NB),w=add(f,"sample",opened);
    long a=open("sample",0);
    check(a>=0 && w>0);
    if(fail){
        check(read(f,out,16)==-14 && next(f,w,opened,0));
    }else{
        check(read(f,out,16)==16 && matches(out,w,opened,0));
    }
    empty(f);
    return 0;
}
int main(int argc,char **argv){
    check(argc==2);
    switch(argv[1][0]){
        case 'e':return errors();
        case 'l':return lifetime();
        case 'd':return directories();
        case 'm':return masks();
        case 'x':return exclude();
        case 'v':return vector();
        case 'r':return replacement();
        case 'b':return wake(0);
        case 'a':return wake(1);
        case 'p':return wake(2);
        case 'o':return overflow();
        case 't':return mapping();
        case 'h':return cwd_watch();
        case 'g':return exchange();
        case 'i':return descriptors();
        case 'j':return execution();
        case 's':return seed();
        case 'c':return cold();
        case 'q':return rollback();
        case 'u':case 'f':return mapped(argv[1][0]=='f');
    }
    return 230;
}
