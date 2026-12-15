// SPDX-License-Identifier: GPL-3.0-or-later
#include "arm_probe.h"
struct usage {
    long sec, us, sys, sub, peak, ix, id, is, minor, major, swap;
    long input, output, sent, received, signals, voluntary, involuntary;
};
_Static_assert(sizeof(struct usage)==144,"LP64");
#define get(who,u) call(165,who,u,0)
#define times(buf) call(153,buf,0,0)
#define clock(id,t) call(113,id,t,0)
#define res(id,t) call(114,id,t,0)
#define child() call(220,17,0,0)
#define collect(p,s,flags,u) four(260,p,s,flags,u)
#define peek(p,i,u) six(95,1,p,i,0x1000004,u,0)
#define leave(n) do{call(93,n,0,0); __builtin_unreachable();}while(0)
#define us(u) (((u).sec+(u).sys)*1000000+(u).us+(u).sub)
static long ns(int id){
    struct duration d;
    if(clock(id,&d))return -1;
    return d.sec*1000000000+d.sub;
}
static int burn(void){
    long start=ns(3);
    if(start<0)return 1;
    do {
        for(int k=0;k<50000;k++)asm volatile("nop");
    }while(ns(3)-start<24000000);
    return 0;
}
static int errors(void){
    struct usage u;
    check(get(-2,0)==-22 && get(2,&u)==-22 && get(0,0)==-14 && get(-1,1)==-14);
    check(!get(1UL<<32,&u) && times(0)>=0 && times(1)==-14);
    check(!res(2,0) && !res(3,0) && clock(2,0)==-14 && clock(3,1)==-14);
    check(clock(77,0)==-22 && res(77,0)==-22);
    long a=six(222,0,8192,3,34,-1,0);
    check(a>0 && !call(226,a+4096,4096,0));
    check(get(1,a+4096-64)==-14 && times(a+4096-8)==-14);
    check(!call(215,a,8192,0));
    return 0;
}
static int clocks(void){
    struct usage u,v;
    struct duration d;
    long a[4],b[4],pid=call(172,0,0,0),tid=call(178,0,0,0);
    check(get(0,&u)==0 && times(a)>=0);
    long start=ns(2);
    check(start>=0 && !burn());
    for(int i=0;i<100000;i++)call(172,0,0,0);
    check(ns(2)-start>=23000000 && times(b)>=0 && !get(1,&v));
    check(us(v)-us(u)>=22000 && b[0]+b[1]>=a[0]+a[1]+1);
    check((v.sys>0 || v.sub>0) && (v.sec>0 || v.us>0));
    check(v.us<1000000 && v.sub<1000000 && !v.ix && !v.id && !v.is && !v.swap);
    for(int i=0;i<3;i++){
        check(ns((~(word)pid<<3)|i)>=0 && ns((~(word)tid<<3)|4|i)>=0);
        check(ns(-8+i)>=0 && ns(-4+i)>=0);
        check(!res(-8+i,&d) && !d.sec && d.sub==(i==2?1:1000000));
    }
    check(!res(2,&d) && !d.sec && d.sub==1);
    check(!res(3,&d) && !d.sec && d.sub==1);
    check(!get(0,&u) && !later() && !get(0,&v) && v.voluntary>u.voluntary);
    return 0;
}
static int touch(void){
    long len=8<<20;
    long p=six(222,0,len,3,34,-1,0);
    check(p>0);
    for(int i=0;i<len;i+=4096)*(volatile char *)(p+i)=1;
    check(!call(215,p,len,0));
    return 0;
}
static int resident(void){
    struct usage u,v;
    check(!get(0,&u) && !touch() && !get(0,&v));
    check(v.peak>=7168 && v.peak>=u.peak && v.minor>u.minor);
    check(!get(1,&u) && u.peak==v.peak);
    return 0;
}
static int waits(int failed){
    int info[32],status=-1;
    struct usage orig,u,v,k;
    check(!get(-1,&orig));
    long p=child();
    check(p>=0);
    if(!p){check(!touch() && !burn());leave(23);}
    check(!peek(p,info,&u) && info[4]==p && info[6]==23);
    check(!peek(p,info,&v) && us(u)==us(v) && u.peak==v.peak);
    check(us(u)>=22000 && u.minor>0 && u.peak>=7168);
    check(!get(-1,&k) && us(k)==us(orig));
    // A second process can recycle the execution slot while p stays a zombie.
    long q=child();
    check(q>=0);
    if(!q)leave(0);
    check(collect(p,&status,0,failed?1:(word)&v)==(failed?-14:p));
    check(status==(23<<8) && collect(p,&status,0,&v)==-10);
    check(!get(-1,&k) && us(k)>=us(u) && k.peak>=u.peak && k.minor>=u.minor);
    check(collect(q,&status,0,&v)==q && !status && us(v)<us(u));
    return 0;
}
static int nested(void){
    struct usage v;
    long p=child();
    check(p>=0);
    if(!p){
        long q=child();
        check(q>=0);
        if(!q){check(!touch() && !burn());leave(0);}
        check(reap(q) && !get(-1,&v) && us(v)>=22000);
        leave(0);
    }
    int status=-1;
    long t[4];
    check(collect(p,&status,0,&v)==p && !status && us(v)>=22000 && v.peak>=7168);
    check(times(t)>=0 && t[2]+t[3]>=1);
    return 0;
}
static int done,rc;
static char stack[32768] __attribute__((aligned(16)));
static struct usage peer_usage;
extern long spawn(word,void *,word,word,int *);
asm(".global spawn\nspawn:\n mov x8,#220\n svc 0\n cbnz x0,1f\n b peer\n1: ret\n");
__attribute__((used,noreturn)) static void peer(void){
    rc=burn() || get(1,&peer_usage);
    leave(0);
}
static int threads(void){
    struct usage own,total;
    done=1;
    check(spawn(0x210f00,stack+sizeof stack,0,0,&done)>0);
    while(__atomic_load_n(&done,__ATOMIC_ACQUIRE))check(!later());
    check(!rc && us(peer_usage)>=22000);
    check(!get(1,&own) && !get(0,&total) && us(total)>=us(own)+us(peer_usage)-2);
    return 0;
}
static int image(char *path){
    char *args[]={path,"after",0};
    check(!touch() && !burn());
    call(221,path,args,0);
    return 201;
}
static int after(void){
    struct usage u;
    check(!get(0,&u) && u.peak>=7168 && us(u)>=22000);
    return 0;
}
static int stopped(void){
    struct usage orig,k,u,v;
    int pipes[2],status=-1;
    check(!get(-1,&orig) && !call(59,pipes,0,0));
    long p=child();
    check(p>=0);
    if(!p){
        char c;
        check(!burn());
        check(!call(129,call(172,0,0,0),19,0));
        check(call(63,pipes[0],&c,1)==1);
        leave(0);
    }
    u.peak=789;
    check(collect(p,&status,1,&u)==0 && u.peak==789);
    check(collect(p,&status,2,&u)==p && status==0x137f && us(u)>=22000);
    check(!get(-1,&k) && us(k)==us(orig));
    check(!call(129,p,18,0));
    check(collect(p,&status,8,&v)==p && status==0xffff && us(v)>=us(u));
    check(!get(-1,&k) && us(k)==us(orig));
    check(call(64,pipes[1],"x",1)==1 && reap(p));
    check(!get(-1,&k) && us(k)>=us(u));
    return 0;
}
static int copies(void){
    struct usage a,b;
    long p=six(222,0,16*4096,3,34,-1,0);
    check(p>0 && !get(0,&a));
    for(int i=0;i<16;i++)check(!get(1,p+i*4096));
    check(!get(0,&b) && b.minor>=a.minor+16);
    check(!call(215,p,16*4096,0));
    return 0;
}
static int durable(int populate){
    // Reboot between writes and reads. The child owns the transfer,
    // including an mmap fault. Its parent consumes usage only at reap.
    struct usage a,b,k;
    check(!call(49,"tmp",0,0));
    long fd=four(56,-100,"account",populate?194:0,0600);
    check(fd>=0 && !get(0,&a));
    long p=child();
    check(p>=0);
    if(!p){
        static char buf[16384];
        if(populate){
            buf[8192]=91;
            check(call(64,fd,buf,sizeof buf)==sizeof buf);
            check(!get(1,&b) && b.output==32 && !b.input);
        }else{
            check(call(63,fd,buf,1)==1);
            check(!get(1,&b) && b.input==16);
            check(four(67,fd,buf,1,1)==1);
            check(!get(1,&k) && b.input==k.input);
            long page=six(222,0,4096,1,2,fd,8192);
            check(page>0 && *(volatile char *)page==91);
            check(!get(1,&k) && k.input==32 && k.major>b.major && !k.output);
        }
        leave(0);
    }
    check(reap(p) && !get(0,&b) && !get(-1,&k));
    check(a.input==b.input && a.output==b.output);
    check((populate?k.output:k.input)==32);
    return 0;
}
static int proc(void){
    check(!burn());
    char buf[2048];
    long fd=call(56,-100,"/proc/self/stat",0);
    check(fd>=0);
    int n=call(63,fd,buf,sizeof buf),i=n;
    while(i>0 && buf[--i]!=')'){}
    check(i>0);
    i+=4;
    long data[16]={0};
    for(int field=4;field<=15;field++){
        while(i<n && buf[i]==' ')i++;
        if(i<n && buf[i]=='-')i++;
        while(i<n && buf[i]>='0' && buf[i]<='9')data[field]=10*data[field]+buf[i++]-'0';
    }
    check(data[10]>0 && data[14]+data[15]>=1);
    return 0;
}
// Also runs on pre-accounting images. Keep guest output outside the
// timed region and sample CLOCK_MONOTONIC instead of the CPU clocks.
static int benchmark(void){
    long out[11];
    for(int k=0;k<11;k++){
        long start=ns(1);
        for(int i=0;i<100000;i++)call(172,0,0,0);
        out[k]=ns(1)-start;
        check(start>=0 && out[k]>0);
    }
    check(call(64,1,out,sizeof out)==sizeof out);
    return 0;
}
int main(int argc,char **argv){
    check(argc==2);
    switch(argv[1][0]){
        case 'b':return benchmark();
        case 'e':return errors();
        case 'c':return clocks();
        case 'r':return resident();
        case 'w':return waits(0);
        case 'n':return nested();
        case 'f':return waits(1);
        case 't':return threads();
        case 'i':return image(argv[0]);
        case 'a':return after();
        case 'p':return proc();
        case 'u':return copies();
        case 's':return stopped();
        case 'W':return durable(1);
        case 'R':return durable(0);
    }
    return 1;
}
