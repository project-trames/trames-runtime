// SPDX-License-Identifier: GPL-3.0-or-later
#include "arm_probe.h"
#define sys(p) call(179,p,0,0)
#define open(p) call(56,-100,p,0)
#define create(p) four(56,-100,p,66,0600)
#define map(n) six(222,0,n,3,0x22,-1,0)
struct info {
    long uptime;
    word load[3],total,free,shared,buffers,swap,swapfree;
    unsigned short tasks;
    unsigned char pad[6];
    word totalhigh,freehigh;
    unsigned unit,reserved;
};
_Static_assert(sizeof(struct info)==112,"sysinfo ABI");
static struct info s;
static char buf[8192];

static long number(char **p){
    long n=0;
    while(**p==' ')(*p)++;
    if(**p<'0'||**p>'9')return -1;
    while(**p>='0'&&**p<='9')n=n*10+*(*p)++-'0';
    return n;
}
static long field(const char *key){
    for(char *p=buf;*p;p++){
        if(p!=buf&&p[-1]!='\n')continue;
        char *v=p;
        const char *k=key;
        while(*k&&*k==*v){k++;v++;}
        if(!*k)return number(&v);
    }
    return -1;
}
static int readall(long fd,int pos){
    long n=call(63,fd,buf+pos,sizeof(buf)-pos-1);
    if(n<=0)return 0;
    buf[pos+n]=0;
    return 1;
}
static int view(const char *path){
    long fd=open(path);
    return fd>=0&&readall(fd,0)&&call(57,fd,0,0)==0;
}
static long hundredths(char **p){
    long sec=number(p);
    if(sec<0||**p!='.')return -1;
    (*p)++;
    char *start=*p;
    long part=number(p);
    return *p-start==2?100*sec+part:-1;
}
static int basic(void){
    check(!sys(&s)&&s.uptime>=0&&s.total&&s.free<=s.total&&s.tasks&&s.unit);
    check(sys(0)==-14&&sys(-16)==-14);
    long p=map(8192);
    check(p>0&&!sys(p+4088));
    check(((struct info*)(p+4088))->total==s.total);
    check(!call(226,p+4096,4096,1)&&sys(p+4088)==-14);
    check(!call(215,p,8192,0));
    check(view("/proc/meminfo")&&field("MemTotal:")*1024==(long)(s.total*s.unit));
    check(field("MemFree:")>=0&&field("Shmem:")>=0&&field("SwapTotal:")>=0);
    check(view("/proc/uptime"));
    char *q=buf;
    long then=hundredths(&q),idle=hundredths(&q);
    check(then>=0&&idle>=0&&*q=='\n'&&!later()&&view("/proc/uptime"));
    q=buf;
    long now=hundredths(&q);
    check(now>then&&hundredths(&q)>=idle);
    check(!sys(&s)&&s.uptime*100>=now&&s.uptime*100<=now+200);
    check(view("/proc/loadavg"));
    q=buf;
    for(int i=0;i<3;i++)check(hundredths(&q)>=0);
    check(number(&q)>=1&&*q++=='/'&&number(&q)>=1&&number(&q)>=0);
    return 0;
}
// Keep measurement loops within an already faulted text page. Growing
// the other cases must not introduce instruction faults inside a sample.
#define ISOLATE __attribute__((noinline, aligned(4096)))
static ISOLATE int anon(void){
    long addr=map(32768);
    volatile char *p=(void*)addr;
    check(addr>0&&!sys(&s));
    word before=s.free;
    for(int i=0;i<32768;i+=4096)check(!p[i]);
    check(!sys(&s)&&s.free==before);
    for(int i=0;i<32768;i+=4096)p[i]=1;
    check(!sys(&s)&&s.free+32768==before);
    check(!call(233,p,8192,4)&&!p[0]&&!p[4096]);
    check(!sys(&s)&&s.free+24576==before);
    check(six(222,p+8192,4096,3,0x32,-1,0)==addr+8192);
    check(!sys(&s)&&s.free+20480==before);
    check(!call(215,p,32768,0)&&!sys(&s)&&s.free==before);
    return 0;
}
static ISOLATE int tasks(void){
    int fds[2];
    check(!sys(&s)&&s.tasks==1&&s.unit==1&&!s.buffers&&!s.swap&&!s.swapfree);
    check(!s.totalhigh&&!s.freehigh&&!s.reserved&&!call(59,fds,0,0));
    // The snapshot precedes copyout. Fault in the destination BSS
    // before measuring the exact parent charge across fork and exit.
    // Keep a known set of dense and sparse leaves live across fork. The
    // physical charge must only increase for actual copyout or user stores.
    long low=map(1024*1024),high=map(64*1024*1024);
    check(low>0&&high>0);
    for(int i=0;i<1024*1024;i+=4096){
        *(volatile char*)(low+i)=17;
        *(volatile char*)(high+i)=19;
    }
    check(view("/proc/meminfo"));
    check(view("/proc/meminfo"));
    long before=field("AnonPages:");
    long tables=field("PageTables:");
    check(before>0 && tables>0);
    long child=six(220,17,0,0,0,0,0);
    check(child>=0);
    if(!child){
        check(call(63,fds[0],buf,1)==1);
        for(int i=0;i<1024*1024;i+=4096)
            check(*(volatile char*)(low+i)==17&&*(volatile char*)(high+i)==19);
        return 0;
    }
    check(!later()&&!sys(&s)&&s.tasks==2);
    check(view("/proc/loadavg"));
    char *q=buf;
    for(int i=0;i<3;i++)check(hundredths(&q)==(long)((s.load[i]*100+32768)/65536));
    check(number(&q)==1&&*q++=='/'&&number(&q)==2&&number(&q)==child);
    check(view("/proc/meminfo"));
    long shared=field("AnonPages:");
    check(shared>=before&&shared<=before+16 && field("PageTables:")>tables);
    for(int i=0;i<1024*1024;i+=8192){
        *(volatile char*)(low+i)=21;
        *(volatile char*)(high+i)=23;
    }
    check(view("/proc/meminfo")&&field("AnonPages:")==shared+1024);
    check(call(64,fds[1],buf,1)==1&&reap(child));
    check(!sys(&s)&&s.tasks==1&&view("/proc/meminfo")&&field("AnonPages:")==before);
    check(field("PageTables:")==tables);
    closefd(fds[0]);closefd(fds[1]);
    return 0;
}
static ISOLATE int archive(void){
    long fd=open("/etc/cache-test");
    check(fd>=0&&view("/proc/meminfo")&&view("/proc/meminfo"));
    long cached=field("Cached:"),anon=field("AnonPages:");
    check(cached>=0&&anon>0);
    for(int pass=0;pass<3;pass++){
        long a=six(222,0,8192,1,2,fd,0),b=six(222,0,4096,1,2,fd,0);
        volatile unsigned char *p=(void*)a,*q=(void*)b;
        check(a>0&&b>0&&p[0]==42&&q[4095]==42&&p[4096]==91&&p[4097]==0);
        // One shared cache frame and one private, zero-padded tail.
        check(view("/proc/meminfo")&&field("Cached:")==cached+4&&field("AnonPages:")==anon+4);
        check(!call(226,a,4096,3));
        p[0]=99;
        check(q[0]==42&&view("/proc/meminfo")&&field("AnonPages:")==anon+8);
        check(!call(233,a,4096,4)&&p[0]==42);
        check(!call(215,a,8192,0)&&!call(226,b,4096,3));
        q[0]=33;
        // Sole-owner promotion must evict the weak entry before reuse.
        check(view("/proc/meminfo")&&field("Cached:")==cached&&field("AnonPages:")==anon+4);
        a=six(222,0,4096,1,2,fd,0);
        check(a>0&&*(volatile char*)a==42&&q[0]==33);
        check(!call(215,a,4096,0)&&!call(215,b,4096,0));
        check(view("/proc/meminfo")&&field("Cached:")==cached&&field("AnonPages:")==anon);
    }
    closefd(fd);
    return 0;
}
static ISOLATE int shared(void){
    check(!six(40,"tmpfs","a","tmpfs",0,0,0));
    long fd=create("a/x"),proc=open("/proc/meminfo");
    check(fd>=0&&proc>=0&&!sys(&s));
    word base=s.shared;
    check(call(63,proc,buf,5)==5&&call(64,fd,buf,4096)==4096);
    check(!sys(&s)&&s.shared==base+4096);
    check(!six(40,"a","b",0,4096,0,0)&&!sys(&s)&&s.shared==base+4096);
    check(readall(proc,5)&&field("Shmem:")*1024==(long)base);
    check(!call(62,proc,0,0)&&readall(proc,0)&&field("Shmem:")*1024==(long)s.shared);
    closefd(proc);
    long p=six(222,0,4096,3,2,fd,0),q=six(222,0,4096,3,2,fd,0);
    check(p>0&&q>0&&*(char*)p==*(char*)q);
    check(view("/proc/meminfo"));
    long anon=field("AnonPages:");
    *(char*)p=9;
    check(*(char*)q!=9&&view("/proc/meminfo")&&field("AnonPages:")==anon+4);
    check(!call(46,fd,0,0)&&!sys(&s)&&s.shared==base);
    check(view("/proc/meminfo")&&field("AnonPages:")==anon);
    check(!call(215,p,4096,0)&&!call(215,q,4096,0));
    check(call(64,fd,buf,4096)==4096&&!call(35,-100,"b/x",0));
    check(!sys(&s)&&s.shared==base+4096);
    closefd(fd);
    check(view("/proc/meminfo")&&field("Shmem:")*1024==(long)base);
    fd=create("a/y");
    check(fd>=0&&call(64,fd,buf,4096)==4096&&!call(35,-100,"a/y",0));
    check(!sys(&s)&&s.shared==base+4096);
    closefd(fd);
    check(!sys(&s)&&s.shared==base);
    return 0;
}
// A private page already detached from the file before fork must
// split again. Shared writes must remain visible across processes.
static ISOLATE int filefork(void){
    long fd=call(279,"inherit",0,0);
    check(fd>=0&&!call(46,fd,4096,0));
    long a=six(222,0,4096,3,2,fd,0),b=six(222,0,4096,3,1,fd,0);
    volatile char *p=(void*)a,*q=(void*)b;
    check(a>0&&b>0);
    q[0]=15;
    check(p[0]==15);
    p[0]=31;
    check(q[0]==15&&!call(226,a,4096,0));
    long child=call(220,17,0,0);
    check(child>=0);
    check(!call(226,a,4096,3));
    if(!child){
        check(p[0]==31&&q[0]==15);
        p[0]=42;
        q[0]=47;
        check(p[0]==42&&!call(233,a,4096,4)&&p[0]==47);
        return 0;
    }
    check(reap(child)&&p[0]==31&&q[0]==47);
    check(!call(233,a,4096,4)&&p[0]==47);
    check(!call(215,a,4096,0)&&!call(215,b,4096,0));
    closefd(fd);
    return 0;
}
int main(int argc,char **argv){
    check(argc==2);
    switch(argv[1][0]){
        case 'b':return basic();
        case 'a':return anon();
        case 't':return tasks();
        case 's':return shared();
        case 'c':return archive();
        case 'f':return filefork();
        case 'w':{
            long fd=create("tmp/cold");
            check(fd>=0&&four(68,fd,buf,128,8176)==128);
            closefd(fd);
            return 0;
        }
        case 'r':{
            long fd=open("tmp/cold");
            long p=six(222,0,12288,3,2,fd,0);
            check(fd>=0&&p>0&&!sys(p+8184)&&!sys(&s));
            struct info *cold=(void*)(p+8184);
            check(cold->total==s.total&&cold->unit==1&&cold->tasks==1);
            check(!*(char*)(p+8183)&&!*(char*)(p+8296));
            check(four(67,fd,buf,128,8176)==128);
            for(int i=0;i<128;i++)check(!buf[i]);
            closefd(fd);
            return 0;
        }
    }
    return 1;
}
