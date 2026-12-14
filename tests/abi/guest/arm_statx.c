// SPDX-License-Identifier: GPL-3.0-or-later
#include "arm_probe.h"

#define cwd -100
#define empty 0x1000
#define pathonly 0x200000
#define query(fd,p,f,m,x) six(291,fd,p,f,m,x,0)
#define setname(p) call(167,15,p,0)
#define getname(p) call(167,16,p,0)
struct timestamp { long sec; unsigned ns, reserved; };
struct attr {
    unsigned mask, block;
    word attributes;
    unsigned links, uid, gid;
    unsigned short mode, reserved;
    word ino, size, blocks, supported;
    struct timestamp atime, birth, change, mtime;
    unsigned rmajor, rminor, major, minor;
    word mount;
    unsigned char rest[104];
};
_Static_assert(sizeof(struct attr)==256,"statx LP64");
static struct attr a,b;
static int same(void){
    return a.ino==b.ino && a.mount==b.mount && a.major==b.major && a.minor==b.minor &&
        a.size==b.size && a.mode==b.mode && a.links==b.links && a.uid==b.uid && a.gid==b.gid;
}
static int files(void){
    long dir=call(56,cwd,".",pathonly);
    long fd=call(56,dir,"sample",pathonly);
    check(fd>=0 && dir>=0 && !query(dir,"sample",0x800,0x7ff,&a));
    check((a.mask&0x17ff)==0x17ff && a.size==4097 && (a.mode&0170000)==0100000);
    check(!query(fd,"",empty|0x4000,0,&b) && same());
    check(!query(fd,0,empty|0x2000,0x1000,&b) && same());
    word st[16];
    check(!call(80,fd,st,0) && st[1]==a.ino && st[6]==a.size && st[8]==a.blocks);
    check(st[9]==(word)a.atime.sec && st[11]==(word)a.mtime.sec && st[13]==(word)a.change.sec);
    check(!query(cwd,"sample",0,0x5000,&b) && (b.mask&0x5000)==0x4000 && b.mount!=a.mount);
    check(!query(fd,"",empty,0x4000,&a) && same());
    return 0;
}
static int invalid(void){
    check(query(cwd,"sample",0x6000,0,&a)==-22);
    check(query(cwd,"sample",0x400,0,&a)==-22);
    check(query(cwd,"sample",0,0x80000000U,&a)==-22);
    check(query(cwd,"sample",0,0x7fffffff,&a)==0);
    check(query(cwd,"",0,0,&a)==-2 && query(cwd,0,0,0,&a)==-14);
    check(query(-1,"",empty,0,&a)==-9 && query(-1,"sample",0,0,&a)==-9);
    check(query(cwd,"sample",0,0,-1)==-14 && query(cwd,-1,0,0,&a)==-14);
    long fd=call(56,cwd,"sample",0);
    check(fd>=0 && query(fd,"leaf",0,0,&a)==-20);
    return 0;
}
static int mounts(void){
    check(!query(cwd,"/",0,0,&a) && (a.attributes&a.supported&0x2000));
    check(!query(cwd,"/proc",0,0,&b) && b.mount!=a.mount && (b.attributes&0x2000));
    check(!query(cwd,"/dev/null",0,0,&a));
    check((a.mode&0170000)==0020000 && a.rmajor==1 && a.rminor==3);
    int p[2];
    check(!call(59,p,0,0) && !query(p[0],"",empty,0,&a));
    check(!query(p[1],"",empty,0,&b) && same() && (a.mode&0170000)==0010000);
    return 0;
}
static int links(void){
    long fd=four(56,cwd,"tmp/file",0xc2,0644);
    check(fd>=0 && call(64,fd,"abc",3)==3);
    check(!call(36,"file",cwd,"tmp/link") && !query(cwd,"tmp/link",0x100,0,&a));
    check(a.size==4 && (a.mode&0170000)==0120000);
    check(!query(cwd,"tmp/link",0,0,&a) && !query(fd,0,empty,0,&b) && same() && a.size==3);
    check(!call(35,cwd,"tmp/file",0) && query(cwd,"tmp/link",0,0,&a)==-2);
    check(!query(fd,"",empty,0,&a) && a.links==0 && a.ino==b.ino && a.size==3);
    return 0;
}
static int named(const char *s){
    char name[16];
    if(getname(name))return 0;
    for(int i=0;i<16;i++){
        if(name[i]!=s[i])return 0;
        if(!name[i])return 1;
    }
    return 0;
}
static int bounds(void){
    char *p=(void *)six(222,0,8192,3,0x22,-1,0);
    check((long)p>0 && !call(226,p+4096,4096,0));
    check(!setname("0123456789abcdefg") && named("0123456789abcde"));
    for(int i=0;i<15;i++)p[4081+i]='x';
    check(!setname(p+4081) && named("xxxxxxxxxxxxxxx"));
    check(setname(p+4082)==-14 && named("xxxxxxxxxxxxxxx"));
    check(getname(p+4088)==-14 && named("xxxxxxxxxxxxxxx"));
    p[4095]=0;
    check(!setname(p+4095) && named(""));
    return 0;
}
static char stack[16384] __attribute__((aligned(16)));
static volatile int joined=1;
extern long spawn(word flags,void *top,word ptid,word tls,volatile int *ctid);
asm(".global spawn\nspawn:\n mov x8,#220\n svc 0\n cbz x0,peer\n ret\n");
__attribute__((used,noreturn)) static void peer(void){
    if(!named("parent") || setname("worker") || !named("worker"))call(94,212,0,0);
    call(93,0,0,0);
    __builtin_unreachable();
}
static int inherit(void){
    check(!setname("parent"));
    long pid=call(220,17,0,0);
    check(pid>=0);
    if(!pid)return !named("parent") || setname("child") || !named("child");
    check(reap(pid) && named("parent"));
    check(spawn(0x210f00,stack+sizeof stack,0,0,&joined)>0);
    for(int i=0;i<100 && joined;i++)check(!later());
    check(!joined && named("parent"));
    return 0;
}
static int mapped(void){
    long fd=four(56,cwd,"tmp/data",0xc2,0600);
    check(fd>=0 && !call(46,fd,24576,0));
    check(four(68,fd,"sample",7,4093)==7 && four(68,fd,"cold-name",10,12286)==10);
    long base=six(222,0,24576,3,2,fd,0);
    check(base>0 && !query(cwd,base+4093,0,0,base+20352));
    struct attr *info=(void *)(base+20352);
    check(info->size==4097 && !setname(base+12286) && named("cold-name"));
    check(!getname(base+8190) && !setname(base+8190) && named("cold-name"));
    return 0;
}
int main(int argc,char **argv,char **env){
    check(argc==2);
    switch(argv[1][0]){
        case 'f':return files();
        case 'e':return invalid();
        case 'm':return mounts();
        case 'l':return links();
        case 'b':return bounds();
        case 'i':return inherit();
        case 'x':return mapped();
        case 'v':check(named("probe"));return 0;
        case 'h':{
            check(named("probe") && !setname("renamed"));
            char *next[]={"not-the-path","verify",0};
            check(call(221,"/missing",next,env)==-2 && named("renamed"));
            call(221,"/bin/probe",next,env);
            return 213;
        }
    }
    return 214;
}
