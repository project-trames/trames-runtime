// SPDX-License-Identifier: GPL-3.0-or-later
// Native cases use scratch mounts under the working directory only.
#include "arm_probe.h"
#define cwd -100
#define tmp 0x404000
#define rw (tmp|2)
#define ex 0x80
#define create 0xc2
#define mount(t,f,data) six(40,"tmpfs",t,"tmpfs",f,data,0)
#define bind(p,q) six(40,p,q,0,4096,0,0)
#define remount(t,f) six(40,0,t,0,4096|32|(f),0,0)
#define openat(d,p,f,m) four(56,d,p,f,m)
#define open(p,f) openat(cwd,p,f,0666)
#define mk(p) call(34,cwd,p,0755)
#define stat(d) call(80,d,st,0)
#define links(d,n) (!stat(d) && (st[2]>>32)==(n))
#define link(d,t) six(37,d,"",cwd,t,4096,0)
#define proc "/proc/self/fd/3"
#define via(t) six(37,cwd,proc,cwd,t,1024,0)
#define unlink(p) call(35,cwd,p,0)
#define rename(p,q) four(38,cwd,p,cwd,q)
#define put(d,p,n) call(64,d,p,n)
#define get(d,n) four(67,d,buf,n,0)
#define cap(p) call(43,p,fs,0)
#define label() four(78,cwd,proc,buf,sizeof(buf))
static word st[16],fs[16],events[128];
static char buf[1024];
static int same(const char *p,const char *q,int n){
    for(int i=0;i<n;i++)if(p[i]!=q[i])return 0;
    return 1;
}
static int basic(void){
    check(call(166,0027,0,0)>=0);
    long f=open("a",rw|CE|ex|0x200);
    check(f>=0 && links(f,0) && (unsigned)st[2]==0100640 && !st[6]);
    check(call(25,f,1,0)==1 && (call(25,f,3,0)&(rw|ex|CE|0x200))==rw);
    check(put(f,"test",4)==4 && get(f,4)==4 && same(buf,"test",4));
    check(!call(82,f,0,0) && !call(83,f,0,0));
    check(!call(44,f,fs,0) && fs[0]==0x1021994);
    long dir=open("a",0);
    check(dir>=0 && call(61,dir,buf,sizeof(buf))==48 && call(61,dir,buf,sizeof(buf))==0);
    check(link(f,"a/exclusive")==-2 && open("a/exclusive",0)==-2);
    closefd(f);
    return 0;
}
static int publish(void){
    long f=open("a",rw);
    check(f==3 && links(f,0));
    word ino=st[1];
    check(put(f,"ready",5)==5 && !mk("a/dir"));
    check(link(f,"a/dir")==-17 && links(f,0));
    check(!link(f,"a/dir/p") && links(f,1) && !via("a/q") && links(f,2));
    long other=open("a/q",2);
    check(other>=0 && !stat(other) && st[1]==ino && get(other,5)==5 && same(buf,"ready",5));
    check(!rename("a/dir/p","a/r") && !unlink("a/q") && links(f,1));
    check(!unlink("a/r") && links(f,0) && link(f,"a/no")==-2 && via("a/no")==-2);
    check(put(other,"A",1)==1 && get(f,5)==5 && buf[0]=='A');
    return 0;
}
static int lifetime(void){
    long f=open("a",rw);
    check(f>=0 && put(f,"old",3)==3 && !link(f,"a/file"));
    closefd(f);
    check(!cap("a"));
    long d=open("a/file",0);
    check(d>=0 && links(d,1) && get(d,3)==3 && same(buf,"old",3));
    long next=open("a",rw);
    check(next>=0 && put(next,"new",3)==3 && !link(next,"a/stage"));
    check(!rename("a/stage","a/file") && links(d,0) && links(next,1));
    closefd(next);
    check(get(d,3)==3 && same(buf,"old",3));
    long newfd=open("a/file",0);
    check(newfd>=0 && get(newfd,3)==3 && same(buf,"new",3));
    return 0;
}
static int magic(void){
    check(!mk("a/sub"));
    long f=open("a/sub",rw);
    check(f==3 && !stat(f));
    word ino=st[1];
    long n=label();
    check(n>17 && same(buf+n-10," (deleted)",10));
    long start=n-10;
    while(start>0 && buf[start-1]>='0' && buf[start-1]<='9')start--;
    check(start>=8 && same(buf+start-8,"/a/sub/#",8));
    word parsed=0;
    for(long i=start;i<n-10;i++)parsed=parsed*10+buf[i]-'0';
    check(parsed==ino);
    buf[n-10]=0;
    check(open(buf,0)==-2);
    check(!rename("a/sub","a/mov") && label()==n && same(buf+start-8,"/a/mov/#",8));
    check(!via("a/named") && label()==n && same(buf+n-10," (deleted)",10));
    long again=open(proc,2);
    check(again>=0 && links(again,1) && st[1]==ino);
    closefd(f);
    check(!cap("a") && put(again,"d",1)==1 && !link(again,"a/another"));
    return 0;
}
static int exclusive(void){
    long f=open("a",tmp|1|ex);
    check(f==3 && put(f,"x",1)==1 && get(f,1)==-9 && via("a/no")==-2);
    long copy=call(23,f,0,0),again=open(proc,2);
    check(copy>=0 && again>=0 && link(copy,"a/x")==-2 && link(again,"a/x")==-2);
    check(get(again,1)==1 && buf[0]=='x');
    return 0;
}
static int errors(void){
    check(open("a",tmp)==-22 && open("a",0x400002)==-22 && open("a",rw|64)==-22);
    check(open("missing",rw)==-2 && open("",rw)==-2 && open(-1,rw)==-14);
    check(openat(-1,".",rw,0600)==-9);
    long file=open("a/n",create);
    check(file>=0 && open("a/n",rw)==-20 && openat(file,".",rw,0)==-20);
    check(!call(36,".",cwd,"a/self") && open("a/self",rw|0x8000)==-20);
    check(open("a/self",rw)>=0);
    check(!mount("b",1,0) && open("b",rw)==-30);
    return 0;
}
static int quota(void){
    check(!mount("b",0,"size=4k,nr_inodes=2") && !cap("b") && fs[6]==1);
    long f=open("b",rw);
    check(f==3 && !cap("b") && !fs[6] && open("b",rw)==-28);
    check(put(f,"x",1)==1 && four(68,f,"z",1,4096)==-28 && !cap("b") && !fs[3]);
    long d=call(23,f,0,0),again=open(proc,0);
    check(d>=0 && again>=0);
    closefd(f);closefd(d);
    check(!cap("b") && !fs[3] && !fs[6] && get(again,1)==1);
    closefd(again);
    check(!cap("b") && fs[3]==1 && fs[6]==1);
    for(int i=0;i<64;i++){
        long next=open("b",rw);
        check(next>=0 && put(next,"x",1)==1);
        closefd(next);
    }
    check(!cap("b") && fs[3]==1 && fs[6]==1);
    return 0;
}
static int mapping(void){
    check(!mount("b",0,"size=4k,nr_inodes=2"));
    long f=open("b",rw);
    check(f>=0 && !call(46,f,4096,0));
    volatile char *p=(void *)six(222,0,4096,3,1,f,0);
    check((long)p>0);
    p[0]='a';
    check(get(f,1)==1 && buf[0]=='a');
    closefd(f);
    check(!cap("b") && !fs[6] && !fs[3] && p[0]=='a');
    check(!call(215,p,4096,0) && !cap("b") && fs[6]==1 && fs[3]==1);
    return 0;
}
static int shared(void){
    long f=open("a",rw);
    check(f>=0 && !call(46,f,4096,0));
    volatile char *p=(void *)six(222,0,4096,3,1,f,0);
    check((long)p>0);
    p[0]='a';
    check(!link(f,"a/m"));
    closefd(f);
    long alias=open("a/m",2);
    check(alias>=0 && get(alias,1)==1 && buf[0]=='a' && put(alias,"x",1)==1 && p[0]=='x');
    check(!call(215,p,4096,0) && !cap("a") && get(alias,1)==1 && buf[0]=='x');
    return 0;
}
static int mounts(void){
    check(!mk("a/sub") && !bind("a/sub","b"));
    long f=open("b",rw);
    check(f>=0 && link(f,"a/sub/x")==-18 && !link(f,"b/x"));
    check(open("a/sub/x",0)>=0 && remount("b",1)==-16);
    closefd(f);
    check(!remount("b",1) && open("b",rw)==-30 && open("a/sub",rw)>=0);
    check(!remount("b",0));
    long d=open("b",rw);
    check(d>=0 && call(39,"b",0,0)==-16 && !call(39,"b",2,0));
    check(put(d,"ok",2)==2 && get(d,2)==2 && link(d,"a/no")==-18);
    return 0;
}
static int filesystem(void){
    check(!bind("a","b"));
    long f=open("a",rw);
    check(f>=0 && !remount("b",1) && open("b",rw)==-30 && put(f,"a",1)==1);
    check(!remount("b",0) && mount("b",33,0)==-16 && !link(f,"a/test"));
    closefd(f);
    check(!mount("b",33,0) && open("a",rw)==-30 && open("a/test",2)==-30);
    check(!remount("b",0) && open("b",rw)==-30);
    check(!mount("b",32,0) && open("a",rw)>=0 && open("b",rw)>=0);
    return 0;
}
static int inherit(void){
    long f=open("a",rw);
    check(f>=0);
    long pid=six(220,17,0,0,0,0,0);
    if(!pid)return put(f,"child",5)!=5 || link(f,"a/child");
    check(!later() && reap(pid) && links(f,1) && get(f,5)==5 && same(buf,"child",5));
    closefd(f);
    check(open("a/child",0)>=0);
    return 0;
}
static int owner(void){
    check(!mk("a/protected") && !call(53,cwd,"a/protected",0700));
    check(!mk("a/group") && !six(54,cwd,"a/group",0,1234,0,0) && !call(53,cwd,"a/group",02777));
    check(!call(49,"a",0,0) && !call(146,1000,0,0) && open("protected",rw)==-13);
    long f=openat(cwd,"group",rw,0600);
    check(f==3 && links(f,0) && (unsigned)st[3]==1000 && (st[3]>>32)==1234);
    check(!via("group/file") && links(f,1));
    return 0;
}
static int metadata(void){
    long f=open("a",rw);
    check(f>=0 && !call(52,f,0601,0) && !six(7,f,"user.test","abc",3,0,0));
    check(!link(f,"a/meta"));
    closefd(f);
    long d=open("a/meta",0);
    check(d>=0 && stat(d)==0 && (st[2]&0777)==0601);
    check(four(10,d,"user.test",buf,16)==3 && same(buf,"abc",3));
    return 0;
}
static int watch(void){
    long f=open("a",rw),w=call(26,NB,0,0);
    check(f==3 && w>=0 && call(27,w,proc,4|2|1024)>0);
    check(!link(f,"a/live"));
    closefd(f);
    check(call(63,w,events,sizeof(events))==16 && (events[0]>>32)==4);
    long alias=open("a/live",2);
    check(alias>=0 && put(alias,"x",1)==1 && call(63,w,events,sizeof(events))==16 && (events[0]>>32)==2);
    closefd(alias);
    check(!unlink("a/live") && call(63,w,events,sizeof(events))==48);
    check((events[0]>>32)==4 && (events[2]>>32)==1024 && (events[4]>>32)==0x8000);
    return 0;
}
static int directory(void){
    long w=call(26,NB,0,0);
    check(w>=0 && call(27,w,"a",32|256|8)>0);
    long f=open("a",rw);
    check(f>=0 && call(63,w,events,sizeof(events))>=32 && (events[0]>>32)==32 && ((char*)&events[2])[0]=='#');
    check(!link(f,"a/public") && call(63,w,events,sizeof(events))==32 && (events[0]>>32)==256);
    check(same((char*)&events[2],"public",7));
    closefd(f);
    check(call(63,w,events,sizeof(events))>=32 && (events[0]>>32)==8 && ((char*)&events[2])[0]=='#');
    return 0;
}
static int isolation(void){
    long anon=open("a",rw);
    check(anon>=0 && !link(anon,"a/pin"));
    long normal=open("a/ordinary",create);
    check(normal>=0 && put(normal,"a",1)==1);
    closefd(normal);closefd(anon);
    check(!cap("a") && open("a/pin",0)>=0 && open("a/ordinary",0)>=0);
    check(!mk("a/sub"));
    long f=open("a/sub",rw);
    check(f>=0 && !call(35,cwd,"a/sub",512) && !cap("a") && put(f,"z",1)==1);
    check(!link(f,"a/outside"));
    return 0;
}
static int relative(void){
    check(!mk("a/sub"));
    long dir=open("a/sub",0x200000);
    check(dir>=0 && !rename("a/sub","a/moved"));
    long f=openat(dir,".",rw,0600);
    check(f>=0 && !six(37,f,"",dir,"made",4096,0) && links(f,1));
    check(open("a/moved/made",0)>=0 && open("a/sub/made",0)==-2);
    check(!unlink("a/moved/made") && link(f,"a/moved/no")==-2);
    return 0;
}
static int pinned(void){
    check(!mount("b",0,"size=4k,nr_inodes=2"));
    long f=open("b",rw);
    check(f==3 && put(f,"p",1)==1);
    long path=open(proc,0x200000);
    check(path>=0 && links(path,0));
    closefd(f);
    check(!cap("b") && !fs[6] && !link(path,"b/kept"));
    closefd(path);
    check(!cap("b") && !fs[6]);
    long d=open("b/kept",0);
    check(d>=0 && links(d,1) && get(d,1)==1 && buf[0]=='p');
    closefd(d);
    check(!unlink("b/kept") && !cap("b") && fs[6]==1 && fs[3]==1);
    return 0;
}
static int volume(void){
    check(open("/tmp",rw)==-95 && open("/proc",rw)==-95);
    check(!mount("b",1,0) && !remount("b",0) && open("b",rw)==-30);
    check(!mount("b",32,0) && open("b",rw)>=0);
    return 0;
}
static int service(void){
    long f=openat(cwd,"/run",rw,0600);
    check(f>=0 && links(f,0) && put(f,"guest",5)==5);
    check(!link(f,"/run/probe-tmpfile"));
    closefd(f);
    long d=open("/run/probe-tmpfile",0);
    check(d>=0 && get(d,5)==5 && same(buf,"guest",5) && !unlink("/run/probe-tmpfile"));
    return 0;
}
int main(int argc,char **argv){
    if(argc!=2)return 253;
    if(argv[1][0]=='S')return service();
    check(!mount("a",0,"mode=1777"));
    switch(argv[1][0]){
        case 'b':return basic();
        case 'p':return publish();
        case 'l':return lifetime();
        case 'm':return magic();
        case 'x':return exclusive();
        case 'e':return errors();
        case 'q':return quota();
        case 'a':return mapping();
        case 's':return shared();
        case 't':return mounts();
        case 'f':return filesystem();
        case 'i':return inherit();
        case 'o':return owner();
        case 'c':return metadata();
        case 'w':return watch();
        case 'd':return directory();
        case 'r':return isolation();
        case 'v':return relative();
        case 'k':return pinned();
        case 'g':return volume();
    }
    return 252;
}
