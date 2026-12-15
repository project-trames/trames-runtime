// SPDX-License-Identifier: GPL-3.0-or-later
// Native cases operate in a disposable, private Linux mount namespace.
#include "arm_probe.h"
#define cwd -100
#define path 0x200000
#define mount(s,t,f) six(40,s,t,0,f,0,0)
#define tmp(t) six(40,"tmpfs",t,"tmpfs",0,0,0)
#define bind(s,t) mount(s,t,4096)
#define rec(s,t) mount(s,t,4096|16384)
#define um(t,f) call(39,t,f,0)
#define mk(t) call(34,cwd,t,0755)
#define cd(t) call(49,t,0,0)
#define jail(t) call(51,t,0,0)
#define pivot(s,t) call(41,s,t,0)
#define op(d,t,f) four(56,d,t,f,0644)
#define open(t,f) op(cwd,t,f)
#define sx(t,a) six(291,cwd,t,0,0x1fff,a,0)
#define exists(t) (!sx(t,a))
#define tree(t,f) call(428,cwd,t,1|(f))
#define attach(d,t) six(429,d,"",cwd,t,4,0)
#define shared (1<<20)
#define private (1<<18)
#define newns 0x20000
static word a[32],b[32];
static char buf[16384];
static int contains(long n,const char *s){
    for(long i=0;i<n;i++){
        long j=0;
        while(s[j] && i+j<n && buf[i+j]==s[j])j++;
        if(!s[j])return 1;
    }
    return 0;
}
static int here(const char *s){
    long n=call(17,buf,sizeof buf,0);
    return n>0 && contains(n,s);
}
static int same(const char *s,const char *t){
    return !sx(s,a) && !sx(t,b) && a[4]==b[4] && a[17]==b[17] && a[18]!=b[18];
}
static int files(void){
    check(!tmp("a"));
    int fd=open("a/x",66),other=open("a/y",66);
    check(fd>=0 && other>=0 && call(64,fd,"abc",3)==3);
    check(bind("a/x","b")==-20 && bind("a","a/y")==-20);
    check(!bind("a/x","a/y") && same("a/x","a/y"));
    int alias=open("a/y",2);
    check(alias>=0 && call(63,alias,buf,3)==3 && buf[2]=='c');
    check(call(35,cwd,"a/y",0)==-16 && um("a/y",0)==-16);
    check(!um("a/y",2) && four(68,alias,"z",1,0)==1);
    check(four(67,fd,buf,1,0)==1 && buf[0]=='z' && !four(67,other,buf,1,0));
    closefd(alias);
    int t=tree("a/x",0);
    check(t>=0 && !attach(t,"a/y") && same("a/y","a/x"));
    closefd(t);
    check(!um("a/y",0));
    return 0;
}
static int exchange(void){
    check(!tmp("a") && !mk("a/old") && !mk("a/new"));
    int before=open(".",path);
    check(before>=0 && !pivot("a","a/old") && !cd("/"));
    check(exists("/old") && exists("/new") && !exists("/a") && here("/"));
    check(op(before,"a",path)>=0 && !cd("/../../new") && here("/new"));
    check(!cd("/") && !um("/old",2) && !exists("/old/proc"));
    check(op(before,"a",path)>=0);
    check(!tmp("/new") && !mk("/new/prior") && !pivot("/new","/new/prior"));
    check(exists("/prior/old") && !exists("/old") && !um("/prior",2));
    return 0;
}
static int stack(void){
    check(!tmp("a") && !mk("a/child") && !cd("a"));
    check(!pivot(".",".") && !um(".",2));
    check(!cd("/child") && !cd("../..") && call(17,buf,sizeof buf,0)==2);
    check(exists("/child") && !exists("/proc"));
    return 0;
}
static int failures(void){
    check(!tmp("a") && !mk("a/o") && !tmp("b") && open("a/file",66)>=0);
    check(pivot("a/o","a/o")==-22 && pivot("a","b")==-22);
    check(pivot("a","a/file")==-20 && pivot("a/file","a")==-20);
    check(pivot("a","a/no")==-2 && pivot("/","a")==-16);
    check(!mount(0,"a",shared) && pivot("a","a/o")==-22 && !mount(0,"a",private));
    check(!mk("a/sub") && !tmp("a/sub") && !mk("a/sub/x"));
    check(!mount(0,"a",shared) && pivot("a/sub","a/sub/x")==-22);
    check(exists("a/o") && exists("a/sub/x") && jail("a/file")==-20 && jail("no")==-2);
    check(!cd("a") && !call(146,1000,0,0));
    check(pivot(".","o")==-1 && jail(".")==-1);
    return 0;
}
static int chroot_case(void){
    check(!tmp("a") && !mk("a/jail") && !mk("a/jail/ok"));
    check(!call(36,"/ok",cwd,"a/jail/link"));
    int out=open(".",path);
    check(out>=0 && !jail("a/jail") && here("(unreachable)"));
    check(exists("/link") && exists("/../ok") && !exists("/a"));
    check(op(out,"a/jail/ok",path)>=0 && !cd("/link") && here("/ok"));
    check(!cd("../../..") && call(17,buf,sizeof buf,0)==2);
    long child=call(220,17,0,0);
    if(!child){
        check(!later() && !call(97,newns,0,0) && exists("/ok"));
        check(!jail("ok") && !exists("/ok"));
        return 0;
    }
    check(reap(child) && exists("/ok"));
    check(!call(50,out,0,0) && exists("a/jail/ok"));
    return 0;
}
static int archive(void){
    check(!bind("/usr","a") && same("a/bin/probe","/bin/probe"));
    int fd=open("a/bin/probe",0);
    check(fd>=0 && call(63,fd,buf,4)==4 && buf[0]==127);
    long addr=six(222,0,4096,5,2,fd,0);
    check(addr>0 && *(char*)addr==127 && !call(215,addr,4096,0));
    closefd(fd);
    check(!tmp("b") && open("b/file",66)>=0 && !bind("/bin/probe","b/file"));
    check(same("b/file","/bin/probe") && open("b/file",1)==-30);
    check(!rec("/","c") && same("c/b/file","b/file") && exists("c/proc/self/stat"));
    check(same("c/proc/sys/fs/mount-max","/proc/sys/fs/mount-max"));
    check(!cd("c/a/bin") && here("/c/a/bin") && !cd("/"));
    check(!bind("/","d") && !exists("d/proc/self") && !exists("d/b/file"));
    int info=open("/proc/self/mountinfo",0);
    long size=call(63,info,buf,sizeof buf);
    check(size>0 && contains(size," /usr /c/a ") && contains(size," /usr/bin/probe /c/b/file "));
    check(!um("c",2) && !um("d",0));
    int t=tree("/usr",0x8000);
    check(t>=0 && !attach(t,"d") && same("d/bin/probe","a/bin/probe"));
    return 0;
}
static int store(int cold){
    check(!bind("tmp","a") && same("tmp","a"));
    if(cold){
        int read=open("a/sub/final",0);
        check(read>=0 && call(63,read,buf,6)==6 && contains(6,"abcdef"));
        int dir=open("a/sub",0);
        check(dir>=0 && call(61,dir,buf,sizeof buf)>0);
        return 0;
    }
    check(!mk("a/sub") && !bind("tmp/sub","b"));
    int fd=open("b/orig",66);
    struct vector v[]={{"abc",3},{"def",3}};
    check(fd>=0 && call(66,fd,v,2)==6 && same("a/sub/orig","b/orig"));
    check(mount(0,"b",4096|32|1)==-16 && mount(0,"tmp",32|1)==-16);
    check(!four(38,cwd,"b/orig",cwd,"b/final") && exists("tmp/sub/final"));
    check(four(38,cwd,"a/sub/final",cwd,"b/other")==-18);
    closefd(fd);
    check(!mount(0,"b",4096|32|1) && open("b/final",1)==-30 && mk("b/no")==-30);
    check(open("a/sub/final",1)>=0 && um("tmp",0)==-16);
    check(!tmp("d") && open("d/f",66)>=0 && !bind("tmp/sub/final","d/f"));
    check(same("d/f","b/final") && !um("d/f",0));
    check(!rec("/","c") && exists("c/tmp/sub/final"));
    return 0;
}
static int copied_cwd(void){
    check(!tmp("a") && !mk("a/old") && !cd("/usr"));
    long child=call(220,newns|17,0,0);
    if(!child){
        check(!pivot("/a","/a/old") && here("/old/usr"));
        check(exists("bin/probe") && exists("/old/usr/bin/probe"));
        check(!cd("..") && here("/old") && !cd("..") && call(17,buf,sizeof buf,0)==2);
        return 0;
    }
    check(reap(child) && here("/usr") && exists("/a/old") && !exists("/old"));
    return 0;
}
static int implicit(void){
    check(!mount(0,"/tmp",shared) && !mk("tmp/peer") && !bind("/tmp","a"));
    check(!tmp("a/peer") && !mk("a/peer/ok") && exists("tmp/peer/ok"));
    check(!um("tmp/peer",0) && !exists("a/peer/ok"));
    check(!mount(0,"/proc",shared) && !bind("/proc","b"));
    check(!tmp("b/sys") && !mk("/proc/sys/local") && exists("b/sys/local"));
    check(!um("b/sys",0) && exists("/proc/sys/fs/nr_open"));
    check(!mount(0,"/tmp",1<<17) && bind("tmp","c")==-22);
    check(!rec("/","c") && !exists("c/tmp/peer") && exists("c/a/peer"));
    return 0;
}
static int roots(void){
    check(!mk("tmp/root") && !rec("/","tmp/root") && !cd("tmp/root"));
    check(!pivot(".",".") && !um(".",2));
    check(exists("/bin/probe") && exists("/tmp/root") && !exists("/tmp/root/usr"));
    int info=open("/proc/self/mountinfo",0);
    long n=call(63,info,buf,sizeof buf);
    check(n>0 && contains(n," / / ") && !contains(n," /tmp/root "));
    check(!call(97,newns,0,0) && exists("/proc/self/status") && here("/"));
    check(!mk("/tmp/root/x") && exists("/tmp/root/x"));
    return 0;
}
static int peers(void){
    check(!mount(0,"/",shared) && !bind("/usr","a"));
    check(!tmp("/usr/bin") && !mk("a/bin/x") && exists("/usr/bin/x"));
    check(!um("a/bin",0) && !exists("/usr/bin/x"));
    check(!tmp("a/lib") && !mk("/usr/lib/y") && exists("a/lib/y"));
    return 0;
}
int main(int argc,char **argv){
    check(argc==2);
    switch(argv[1][0]){
        case 'f':return files();
        case 'p':return exchange();
        case 's':return stack();
        case 'e':return failures();
        case 'j':return chroot_case();
        case 'a':return archive();
        case 'w':return store(0);
        case 'r':return store(1);
        case 'k':return copied_cwd();
        case 'i':return implicit();
        case 'v':return roots();
        case 'g':return peers();
    }
    return 255;
}
