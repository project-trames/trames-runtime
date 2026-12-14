// SPDX-License-Identifier: GPL-3.0-or-later
#include "arm_probe.h"

#define cwd -100
#define empty 0x1000
#define nofollow 0x100
#define pathonly 0x200000
#define fresh 0xc2
#define open(p,f) four(56,cwd,p,f,0600)
#define chmod(p,m) call(53,cwd,p,m)
#define fchmod(fd,m) call(52,fd,m,0)
#define chmod2(fd,p,m,f) four(452,fd,p,m,f)
#define chown(fd,p,u,g,f) six(54,fd,p,u,g,f,0)
#define fchown(fd,u,g) call(55,fd,u,g)
#define unlink(p) call(35,cwd,p,0)
#define link(p,q) six(37,cwd,p,cwd,q,0,0)
#define symlink(p,q) call(36,p,cwd,q)
#define stat(fd,p,flags) four(79,fd,p,s,flags)
#define fstat(fd) call(80,fd,s,0)
static unsigned s[32];
static int is(unsigned mode,unsigned uid,unsigned gid) {
    return s[4]==mode && s[6]==uid && s[7]==gid;
}
static int paths(void) {
    long fd=open("tmp/path",fresh), dir=open("tmp",pathonly);
    long u=call(175,0,0,0), g=call(177,0,0,0);
    check(fd>=0 && dir>=0);
    check(!four(53,dir,"path",0100611,-1));
    check(!fstat(fd) && is(0100611,u,g));
    check(!fchown(fd,u,-1) && !chown(dir,"path",-1,g,0));
    check(!chmod2(dir,"path",0641,nofollow));
    check(!fstat(fd) && is(0100641,u,g));
    long p=open("tmp/path",pathonly);
    check(p>=0 && fchmod(p,0)==-9 && fchown(p,u,g)==-9);
    check(chmod2(p,0,0600,empty)==-14 && chown(p,0,u,g,empty)==-14);
    check(!chmod2(p,"",0604,empty) && !chown(p,"",u,g,empty));
    check(!fstat(fd) && is(0100604,u,g));
    check(!symlink("path","tmp/sym"));
    check(chmod2(dir,"sym",0777,nofollow)==-95);
    check(!chown(dir,"sym",u,g,nofollow) && !chmod("tmp/sym",0640));
    check(!stat(dir,"sym",nofollow) && is(0120777,u,g));
    check(!link("tmp/path","tmp/alias") && !unlink("tmp/path"));
    check(!fchmod(fd,0601) && !stat(dir,"alias",0) && is(0100601,u,g));
    check(!unlink("tmp/alias") && !fchmod(fd,0611));
    check(!fstat(fd) && !s[5] && is(0100611,u,g));
    check(!unlink("tmp/sym"));
    return 0;
}
static int errors(void) {
    check(fchmod(cwd,0)==-9 && fchown(cwd,-1,-1)==-9);
    check(chmod("",0)==-2 && chown(cwd,"",-1,-1,0)==-2);
    check(chmod2(cwd,"tmp",0,1)==-22 && chown(cwd,"tmp",-1,-1,2)==-22);
    check(chmod2(-1,"",0,empty)==-9 && chown(-1,"",-1,-1,empty)==-9);
    check(chmod(0,0)==-14 && chown(cwd,0,-1,-1,0)==-14);
    check(chmod("tmp/unknown",0)==-2 && chown(-1,"relative",-1,-1,0)==-9);
    return 0;
}
static int devices(void) {
    int p[2];
    long u=call(175,0,0,0), g=call(177,0,0,0);
    check(!call(59,p,0,0) && !fchmod(p[0],0640) && !fchown(p[1],u,g));
    check(!fstat(p[1]) && is(010640,u,g));
    check(!four(199,1,1,0,p) && !fchmod(p[0],0600) && !fchown(p[0],u,g));
    check(!fstat(p[0]) && is(0140600,u,g));
    check(!fstat(p[1]) && is(0140777,u,g));
    long ep=call(20,0,0,0), event=call(19,0,0,0);
    check(ep>=0 && event>=0 && fchmod(ep,0600)==-95 && fchown(event,u,g)==-95);
    return 0;
}
static int seed(void) {
    check(chmod("sample",0600)==-30 && chown(cwd,"sample",1,2,0)==-30);
    check(!stat(cwd,"tmp",0) && is(041777,0,0));
    check(!chown(cwd,"tmp",0,22,0) && !chmod("tmp",03777));
    long a=open("tmp/a",fresh);
    check(a>=0 && !fchmod(a,06751) && !fchown(a,120,34));
    check(!fstat(a) && is(0100751,120,34));
    check(!fchmod(a,06751) && !fchown(a,-1,-1));
    check(!fstat(a) && is(0100751,120,34) && !link("tmp/a","tmp/b"));
    check(!symlink("a","tmp/s") && !chown(cwd,"tmp/s",42,37,nofollow));
    check(!stat(cwd,"tmp/s",nofollow) && is(0120777,42,37));
    check(stat(cwd,"tmp/s",0)==-13 && chmod("tmp/s",0600)==-13);
    check(!stat(cwd,"tmp/a",0) && is(0100751,120,34));
    check(!call(33,cwd,"tmp/socket",0140700) && !chmod("tmp/socket",0777));
    check(!chown(cwd,"tmp/socket",20,21,0));
    check(!call(34,cwd,"tmp/dir",0755) && !chown(cwd,"tmp/dir",120,-1,0));
    check(!call(49,"tmp/dir",0,0) && !chmod2(cwd,"",02750,empty));
    check(!chown(cwd,"",-1,22,empty));
    return 0;
}
static int user(void) {
    check(!call(144,34,0,0) && !call(146,120,0,0));
    check(!stat(cwd,"tmp",0) && is(043777,0,22));
    check(chmod("tmp",0)==-1 && chown(cwd,"tmp/a",0,-1,0)==-1);
    check(!chmod("tmp/a",06750) && !stat(cwd,"tmp/b",0) && is(0106750,120,34));
    long fd=open("tmp/b",2);
    check(fd>=0 && call(64,fd,"x",1)==1);
    check(!fstat(fd) && is(0100750,120,34));
    check(!fchmod(fd,04750) && !call(46,fd,10,0));
    check(!stat(cwd,"tmp/a",0) && is(0100750,120,34));
    int pair[2];
    check(!call(59,pair,0,0) && !fchmod(pair[0],0400));
    check(four(439,pair[1],"",2,empty)==-13 && !four(439,pair[1],"",4,empty));
    check(!call(34,cwd,"tmp/dir/sub",0755));
    check(!stat(cwd,"tmp/dir/sub",0) && is(042755,120,22));
    long newfd=open("tmp/dir/new",fresh);
    check(newfd>=0 && !fchmod(newfd,02751));
    check(!fstat(newfd) && is(0100751,120,22));
    check(!fchown(newfd,-1,34) && !fstat(newfd) && is(0100751,120,34));
    check(!symlink("new","tmp/dir/sym"));
    check(!stat(cwd,"tmp/dir/sym",nofollow) && is(0120777,120,22));
    check(!link("tmp/dir/new","tmp/alias") && !unlink("tmp/alias"));
    check(chmod("tmp/socket",0400)==-1 && unlink("tmp/socket")==-1);
    check(link("tmp/socket","tmp/alias")==-1);
    check(four(38,cwd,"tmp/a",cwd,"tmp/socket")==-1);
    check(!stat(cwd,"tmp/socket",0) && is(0140777,20,21));
    return 0;
}
static int reopen(void) {
    check(!stat(cwd,"tmp",0) && is(043777,0,22));
    check(!stat(cwd,"tmp/a",0) && is(0100750,120,34) && s[5]==2);
    check(stat(cwd,"tmp/s",0)==-13);
    check(!chmod("tmp/a",0644) && !stat(cwd,"tmp/b",0) && is(0100644,120,34));
    check(!stat(cwd,"tmp/dir",0) && is(042750,120,22));
    check(!stat(cwd,"tmp/dir/new",0) && is(0100751,120,34));
    check(!stat(cwd,"tmp/dir/sub",0) && is(042755,120,22));
    check(!stat(cwd,"tmp/dir/sym",nofollow) && is(0120777,120,22));
    check(!stat(cwd,"tmp/s",nofollow) && is(0120777,42,37));
    check(!stat(cwd,"tmp/socket",0) && is(0140777,20,21));
    check(!call(144,33,0,0) && !call(146,99,0,0));
    check(open("tmp/dir/new",0)==-13 && open("tmp/a",2)==-13);
    check(unlink("tmp/b")==-1 && link("tmp/b","tmp/c")==-1);
    check(!stat(cwd,"tmp/b",0) && is(0100644,120,34));
    return 0;
}
static char stack[16384] __attribute__((aligned(16)));
static volatile int joined=1;
static long old,other;
extern long spawn(word flags,void *top,word ptid,word tls,volatile int *ctid);
asm(".global spawn\nspawn:\n mov x8,#220\n svc 0\n cbz x0,peer\n ret\n");
__attribute__((used,noreturn)) static void peer(void) {
    if (later() || call(24,other,old,0)!=old || fchmod(old,0622))
        call(94,202,0,0);
    call(93,0,0,0);
    __builtin_unreachable();
}
static int threads(void) {
    old=open("tmp/first",fresh);
    other=open("tmp/second",fresh);
    check(old>=0 && other>=0);
    check(spawn(0x210f00,stack+sizeof stack,0,0,&joined)>0);
    check(!fchmod(old,0611));
    for (int i=0;i<100 && joined;i++) check(!later());
    check(!joined && !stat(cwd,"tmp/first",0) && is(0100611,0,22));
    check(!fstat(old) && is(0100622,0,22));
    return 0;
}
static int concurrent(void) {
    long child=call(220,17,0,0);
    check(child>=0);
    if (!child) {
        check(!call(146,120,0,0) && !chmod("tmp/a",0600));
        return 0;
    }
    check(!chown(cwd,"tmp/socket",13,14,0) && reap(child));
    check(!stat(cwd,"tmp/b",0) && is(0100600,120,34));
    check(!stat(cwd,"tmp/socket",0) && is(0140777,13,14));
    return 0;
}
int main(int argc,char **argv) {
    check(argc==2);
    switch(argv[1][0]) {
        case 'p': return paths();
        case 'e': return errors();
        case 'd': return devices();
        case 's': return seed();
        case 'u': return user();
        case 'r': return reopen();
        case 't': return threads();
        case 'c': return concurrent();
    }
    return 230;
}
