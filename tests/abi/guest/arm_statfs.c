// SPDX-License-Identifier: GPL-3.0-or-later
#include "arm_probe.h"
#define open(name,flags) four(56,-100,name,flags,0600)
#define statfs(name,p) call(43,name,p,0)
#define fstatfs(fd,p) call(44,fd,p,0)
#define unlink(name) call(35,-100,name,0)
#define pathonly 0x200000
#define fresh 0xc2
#define trames 0x5452414d4553UL
#define pipefs 0x50495045
#define sockfs 0x534f434b
#define anonfs 0x09041934

struct info {
    word magic,block,total,free,available,files,ffree,id,name,frag,flags,spare[4];
};
_Static_assert(sizeof(struct info)==120,"LP64 statfs");
static struct info a,b;
static int valid(struct info *s) {
    return s->block>0 && s->frag>0 && s->name>0 && s->available<=s->free &&
           s->free<=s->total && s->ffree<=s->files && (s->flags&32) &&
           !(s->spare[0]|s->spare[1]|s->spare[2]|s->spare[3]);
}
static int paths(void) {
    long fd=open("sample",pathonly);
    check(fd>=0 && !statfs("sample",&a) && !fstatfs(fd,&b));
    check(valid(&a) && valid(&b) && a.magic==b.magic && a.id==b.id && a.total==b.total);
    check(statfs("",&a)==-2 && statfs("missing",0)==-2);
    check(statfs("sample/path",&a)==-20 && statfs(0,&a)==-14);
    check(statfs("sample",-1)==-14 && fstatfs(fd,0)==-14);
    closefd(fd);
    check(fstatfs(fd,0)==-9 && fstatfs(-100,&a)==-9);
    return 0;
}
static int special(int fd,word magic) {
    word meta[16];
    if (call(80,fd,meta,0) || fstatfs(fd,&a)) return 0;
    return valid(&a) && a.magic==magic && a.block==4096 && a.frag==4096 &&
           a.id==meta[0] && a.flags==32 && !a.total && !a.files && a.name==255;
}
static int devices(void) {
    int p[2];
    check(!call(59,p,0,0) && special(p[0],pipefs));
    check(!fstatfs(p[1],&b) && b.magic==a.magic && b.id==a.id);
    long fd=call(198,1,1,0);
    check(fd>=0 && special(fd,sockfs));
    long list[]={call(19,0,0,0),call(20,0,0,0),call(85,1,0,0)};
    for (int i=0;i<3;i++) {
        check(list[i]>=0 && special(list[i],anonfs));
    }
    return 0;
}
static int archive(void) {
    check(!statfs("/",&a) && !statfs("/bin/probe",&b));
    check(a.magic==trames && valid(&a) && a.id==b.id && a.total==b.total);
    check(a.total && a.files && !a.free && !a.ffree && (a.flags&3)==3);
    check(!statfs("/dev/null",&b) && a.id==b.id);
    check(!fstatfs(0,&b) && b.magic==pipefs);
    return 0;
}
static int quota(void) {
    long dir=open("tmp",pathonly);
    check(dir>=0 && !fstatfs(dir,&a) && valid(&a));
    check(a.total==8 && a.free==8 && !(a.flags&1) && (a.flags&2));
    check(!statfs("/",&b) && a.id!=b.id);
    word meta[16];
    check(!call(80,dir,meta,0) && meta[0]==a.id);
    long f=open("tmp/data",fresh);
    check(f>=0 && !call(46,f,4097,0) && !statfs("tmp/data",&b));
    check(valid(&b) && a.id==b.id && b.free==6 && b.ffree+1==a.ffree);
    check(call(46,f,32769,0)==-28 && !fstatfs(f,&b) && b.available==6);
    check(!call(46,f,4096,0) && !unlink("tmp/data"));
    check(!fstatfs(f,&b) && b.free==7 && !fstatfs(dir,&b) && b.available==7);
    closefd(f);
    check(!statfs("tmp",&b) && b.free==8 && b.ffree==a.ffree);
    return 0;
}
static int seed(void) {
    long fd=open("tmp/data",fresh);
    check(fd>=0 && !call(46,fd,16384,0));
    check(!call(36,"data",-100,"tmp/alias"));
    check(!call(36,"/sample",-100,"tmp/outer"));
    return 0;
}
static int reopen_volume(void) {
    check(!statfs("tmp",&a) && a.total==8 && a.available==4);
    check(!statfs("tmp/alias",&b) && a.id==b.id && b.available==4);
    check(!statfs("tmp/outer",&b) && a.id!=b.id && (b.flags&1));
    long fd=open("tmp/outer",pathonly|0x8000);
    check(fd>=0 && !fstatfs(fd,&b) && a.id==b.id);
    check(!unlink("tmp/data") && !statfs("tmp",&b) && b.available==8);
    check(statfs("tmp/alias",&a)==-2);
    return 0;
}
static int mapped(int fail) {
    long fd=open("tmp/data",0);
    check(fd>=0);
    long base=six(222,0,16384,3,2,fd,0);
    check(base>0);
    struct info *out=(void *)(base+8192-56);
    if (fail) {
        check(fstatfs(fd,out)==-14);
        check(!statfs("tmp",&a) && a.total==8);
    } else {
        check(!fstatfs(fd,out) && valid(out) && out->available==4);
        check(!statfs("sample",out) && (out->flags&1));
    }
    return 0;
}
static char stack[16384] __attribute__((aligned(16)));
static volatile int joined=1;
static long old,other;
extern long spawn(word flags,void *top,word ptid,word tls,volatile int *ctid);
asm(".global spawn\nspawn:\n mov x8,#220\n svc 0\n cbz x0,peer\n ret\n");
__attribute__((used,noreturn)) static void peer(void) {
    if (later() || call(24,other,old,0)!=old ||
        fstatfs(old,&b) || !(b.flags&1) || statfs("tmp",&b) || b.available!=4)
        call(94,202,0,0);
    call(93,0,0,0);
    __builtin_unreachable();
}
static int replace(void) {
    old=open("tmp/data",0);
    other=open("sample",0);
    check(old>=0 && other>=0);
    check(spawn(0x210f00,stack+sizeof stack,0,0,&joined)>0);
    check(!fstatfs(old,&a) && a.available==4 && !(a.flags&1));
    check(!fstatfs(old,&a) && (a.flags&1));
    for (int i=0;i<100 && joined;i++) check(!later());
    check(!joined);
    return 0;
}
static int processes(void) {
    long child=call(220,17,0,0);
    check(child>=0);
    check(!statfs("tmp",&a) && a.total==8 && a.free==4);
    if (!child) return 0;
    check(reap(child) && a.total==8);
    return 0;
}
int main(int argc,char **argv) {
    check(argc==2);
    switch(argv[1][0]) {
        case 'p': return paths();
        case 'd': return devices();
        case 'a': return archive();
        case 'q': return quota();
        case 's': return seed();
        case 'r': return reopen_volume();
        case 'm': case 'f': return mapped(argv[1][0]=='f');
        case 't': return replace();
        case 'c': return processes();
    }
    return 230;
}
