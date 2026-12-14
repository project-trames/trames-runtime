// SPDX-License-Identifier: GPL-3.0-or-later
#include "arm_probe.h"
#define open(p,f) four(56,-100,p,f,0)
#define io(f,c,a) call(29,f,c,a)
#define read(f,p,n) call(63,f,p,n)
#define write(f,p,n) call(64,f,p,n)
#define fork() six(220,17,0,0,0,0,0)
#define mount(p,o) six(40,"devpts",p,"devpts",2,o,0)
#define remount(p,f,o) six(40,0,p,0,32|(f),o,0)
#define unmount(p,f) call(39,p,f,0)
#define peer(m,f) io(m,0x5441,f)
#define number(m,v) io(m,0x80045430,v)
#define lock(m,v) io(m,0x40045431,v)
#define rw 0x102
#define pts "/dev/pts"
#define ptmx "/dev/ptmx"
#define opt "newinstance,gid=5,mode=620,ptmxmode=666,max=2"

static unsigned char buf[4096];
static int zero,one=1;
static int equal(const unsigned char *p,const char *s,int n){
    for(int i=0;i<n;i++)if(p[i]!=(unsigned char)s[i])return 0;
    return 1;
}
static int receive(long f,const char *s,int n){
    return read(f,buf,n)==n && equal(buf,s,n);
}
static int controls(long m){
    int value=99;
    check(number(m,&value)==0 && value>=0);
    check(number(m,-1)==-14 && lock(m,-1)==-14);
    check(!io(m,0x80045439,&value) && value==1 && peer(m,rw)==-5);
    check(!lock(m,&zero) && !io(m,0x80045439,&value) && !value);
    long s=peer(m,rw|CE|NB);
    check(s>=0 && call(25,s,1,0)==1 && (call(25,s,3,0)&NB));
    check(number(s,&value)==-25 && read(s,buf,1)==-11);
    check(call(62,s,0,0)==-29 && call(62,m,0,0)==-29);
    short win[4]={33,91,0,0};
    check(!io(m,0x5414,win) && !io(s,0x5413,buf) && buf[0]==33 && buf[2]==91);
    check(!io(s,0x5401,buf) && (buf[12]&10)==10);
    buf[12]&=~10;
    check(!io(s,0x5402,buf) && write(m,"x",1)==1 && receive(s,"x",1));
    check(!lock(m,&one) && write(s,"b",1)==1 && receive(m,"b",1));
    check(peer(m,rw)==-5 && read(s,buf,1)==-5 && write(s,"z",1)==-5);
    check(!lock(m,&zero) && write(s,"z",1)==-5);
    check(peer(m,rw)>=0 && write(s,"z",1)==1 && receive(m,"z",1));
    return 0;
}
static int records(long m,long s){
    check(write(m,"ab\177c\r",5)==5 && receive(s,"ac\n",3));
    check(receive(m,"ab\b \bc\r\n",8));
    check(write(m,"\004",1)==1 && read(s,buf,1)==0);
    check(write(s,"x\n",2)==2 && receive(m,"x\r\n",3));
    check(write(m,"abc\n",4)==4 && receive(m,"abc\r\n",5));
    check(!io(s,0x540b,0));
    check(!io(s,0x5401,buf));
    buf[12]&=~8;
    check(!io(s,0x5402,buf) && write(m,"xyz\n",4)==4);
    check(receive(s,"x",1) && receive(s,"yz\n",3));
    struct vector v[2]={{"a",1},{"b",1}};
    check(call(66,s,v,2)==2 && receive(m,"ab",2));
    return 0;
}
static int packet(long m,long s){
    int value=-1;
    check(!io(m,0x5420,&one) && !io(m,0x80045438,&value) && value==1);
    check(write(s,"XY",2)==2 && receive(m,"\0XY",3));
    check(!io(s,0x540b,2) && receive(m,"\003",1));
    check(!io(s,0x540a,0) && receive(m,"\004",1));
    check(!io(s,0x540a,1) && receive(m,"\010",1));
    check(!io(m,0x5420,&zero) && write(s,"Y",1)==1 && receive(m,"Y",1));
    return 0;
}
static int aliases(long m,long s){
    long a=call(23,s,0,0),b=call(23,m,0,0);
    check(a>=0 && b>=0);
    closefd(s);closefd(m);
    check(write(a,"u",1)==1);
    closefd(a);
    check(receive(b,"u",1) && read(b,buf,1)==-5);
    s=peer(b,rw);
    check(s>=0 && write(s,"v",1)==1 && receive(b,"v",1));
    closefd(b);
    check(read(s,buf,1)==0 && write(s,"z",1)==-5);
    return 0;
}
static int block(long m,long s){
    long ep=call(20,0,0,0);
    struct event e={1|0x80000000,73};
    check(ep>=0 && ctl(ep,1,m,&e)==0 && wait(ep,&e,1,0)==0);
    long child=fork();
    if(!child){
        closefd(m);
        check(!later() && write(s,"xyz",3)==3);
        check(receive(s,"a\n",2));
        return 0;
    }
    check(child>0);
    closefd(s);
    check(wait(ep,&e,1,2000)==1 && (e.mask&1) && e.data==73);
    check(receive(m,"xyz",3) && write(m,"a\n",2)==2);
    check(reap(child) && receive(m,"a\r\n",3));
    check(wait(ep,&e,1,2000)==1 && (e.mask&16));
    return 0;
}
static int session(long m,long s,int shell){
    long child=fork();
    if(!child){
        closefd(m);
        long pid=call(172,0,0,0);
        int value=0;
        check(call(157,0,0,0)==pid && open("/dev/tty",rw)==-6);
        check(!io(s,0x540e,0) && !io(s,0x5429,&value) && value==pid);
        long tty=open("/dev/tty",rw);
        check(tty>=0 && !io(tty,0x540f,&value) && value==pid && !io(s,0x5410,&value));
        if(!shell){check(write(tty,"T",1)==1);return 0;}
        for(int i=0;i<3;i++)check(call(24,s,i,0)==i);
        closefd(tty);closefd(s);
        char *args[]={"/bin/dash","-c","test -t 0 && test -t 1 && read x && printf 'got %s\\n' \"$x\"",0};
        call(221,args[0],args,0);
        return 251;
    }
    check(child>0);
    closefd(s);
    if(shell)check(write(m,"hello\n",6)==6 && receive(m,"hello\r\n",7));
    check(reap(child));
    if(shell)check(receive(m,"got hello\r\n",11));
    else check(receive(m,"T",1));
    return 0;
}
static int paths(long m,long s){
    word st[16],fs[16];int n;
    check(!number(m,&n) && n==0);
    check(!six(40,"proc","/proc","proc",0,0,0));
    check(m<10);
    char info[]="/proc/self/fdinfo/0";
    info[sizeof(info)-2]+=(char)m;
    long f=open(info,0);
    check(f>=0);
    long count=read(f,buf,sizeof(buf));
    int index=0;
    for(long i=0;i+13<=count;i++)if(equal(buf+i,"tty-index:\t0\n",13))index=1;
    check(index);
    closefd(f);
    check(!call(80,m,st,0) && st[4]==0x502 && st[1]==2);
    check(!call(80,s,st,0) && st[4]==0x8800 && st[1]==3 && (st[2]&0777)==0620 && st[3]>>32==5);
    check(!call(44,m,fs,0) && fs[0]==0x1cd1);
    check(!call(52,s,0604,0) && !call(80,s,st,0) && (st[2]&0777)==0604);
    check(open(pts "/00",rw)==-2 && open(pts "/0",rw)>=0);
    long d=open(pts,0),used=call(61,d,buf,sizeof(buf));
    int found=0;
    for(long i=0;i<used;){
        check(used-i>=20 && buf[i+16]>0);
        if(equal(buf+i+19,"0",2)){check(buf[i]==3 && buf[i+6]==0);found|=1;}
        if(equal(buf+i+19,"ptmx",5))found|=2;
        i+=buf[i+16];
    }
    check(found==3);
    long path=open(pts "/0",0x200000);
    check(path>=0 && number(path,&n)==-9);
    closefd(m);
    check(open(pts "/0",rw)==-2 && !call(80,path,st,0) && st[2]>>32==0);
    return 0;
}
static int mounts(long m,long s){
    int n;
    check(mount("/run","max=-1")==-22 && !mount("/run",opt));
    long a=open("/run/ptmx",rw),b=open(pts "/ptmx",rw);
    check(a>=0 && b>=0 && !number(a,&n) && n==0 && !number(b,&n) && n==1);
    check(open(ptmx,rw)==-28 && unmount(pts,0)==-16);
    closefd(b);
    check(remount(pts,4,"mode=8")==-22);
    check(!remount(pts,4,opt) && open(ptmx,rw)==-13 && peer(m,rw)==-13);
    check(!remount(pts,0,"mode=600,ptmxmode=666,max=1") && open(ptmx,rw)==-28);
    check(!unmount(pts,2) && open(ptmx,rw)<0 && write(s,"k",1)==1 && receive(m,"k",1));
    check(!mount(pts,opt));
    long c=open(ptmx,rw);
    check(c>=0 && !number(c,&n) && n==0 && read(c,buf,0)==0);
    closefd(c);
    check(!unmount(pts,0));
    return 0;
}
static int faults(long m,long s){
    check(write(s,"abc",3)==3 && read(m,-1,3)==-14 && receive(m,"abc",3));
    check(write(m,"abc\n",4)==4 && read(s,-1,4)==-14 && receive(s,"abc\n",4));
    check(receive(m,"abc\r\n",5));
    struct vector v[2]={{"a",1},{(void*)1,1}};
    check(call(66,s,v,2)==1 && receive(m,"a",1));
    check(!io(m,0x5420,&one) && !io(s,0x540b,2) && read(m,-1,1)==-14 && receive(m,"\003",1));
    return 0;
}
struct action { word handler,flags,restorer,mask; };
static volatile int seen;
static void handler(int n){seen|=1<<n;}
static int signals(long m,long s){
    closefd(s);
    long child=fork();
    if(!child){
        check(call(157,0,0,0)>0);
        s=peer(m,2);
        check(s>=0 && !io(s,0x5401,buf));
        buf[12]&=~8;
        check(!io(s,0x5402,buf));
        closefd(m);
        struct action a={(word)handler,0,0,0};
        check(!four(134,2,&a,0,8) && !four(134,28,&a,0,8) && !four(134,1,&a,0,8));
        check(write(s,"R",1)==1);
        for(int i=0;i<100 && !(seen&4);i++)later();
        check((seen&4) && write(s,"I",1)==1);
        for(int i=0;i<100 && !(seen&(1<<28));i++)later();
        check((seen&(1<<28)) && write(s,"W",1)==1);
        for(int i=0;i<100 && !(seen&2);i++)later();
        check((seen&2) && open("/dev/tty",rw)==-6);
        return 0;
    }
    check(child>0);
    // The first slave closed before fork. Wait for the child to reopen
    // before consuming its readiness marker.
    for(int i=0;i<100;i++){
        long n=read(m,buf,1);
        if(n==1 && buf[0]=='R')break;
        check(n==-5 && i!=99);
        later();
    }
    check(write(m,"\003",1)==1 && receive(m,"I",1));
    short win[4]={21,73,0,0};
    check(!io(m,0x5414,win) && receive(m,"W",1));
    closefd(m);
    check(reap(child));
    return 0;
}
static int pressure(long m,long s){
    check(!io(s,0x5401,buf));
    buf[12]&=~10;
    check(!io(s,0x5402,buf) && !call(25,m,4,NB));
    for(int i=0;i<4096;i++)buf[i]='x';
    long total=0,n;
    while((n=write(m,buf,4096))>0){total+=n;check(total<=65536);}
    check(n==-11 && total>0 && !call(25,m,4,0));
    long child=fork();
    if(!child){
        closefd(s);
        struct vector v[2]={{"A",1},{"B",1}};
        check(call(66,m,v,2)==2 && receive(m,"D",1));
        return 0;
    }
    check(child>0 && !later());
    closefd(m);
    while(total>0){
        n=read(s,buf,total>4096?4096:total);
        check(n>0);
        for(long i=0;i<n;i++)check(buf[i]=='x');
        total-=n;
    }
    check(receive(s,"AB",2) && write(s,"D",1)==1 && reap(child));
    return 0;
}
int main(int argc,char **argv){
    if(argc<2)return 252;
    char k=argv[1][0];
    if(argc>2){
        check(!six(40,"devtmpfs","/dev","devtmpfs",2,"mode=755,size=4m",0));
        check(!call(34,-100,pts,0755) && !mount(pts,opt));
    }
    long m=open(ptmx,rw);
    check(m>=0);
    if(k=='c')return controls(m);
    check(!lock(m,&zero));
    long s=peer(m,rw);
    check(s>=0);
    switch(k){
        case 'r':return records(m,s);
        case 'g':return signals(m,s);
        case 'w':return pressure(m,s);
        case 'p':return packet(m,s);
        case 'a':return aliases(m,s);
        case 'b':return block(m,s);
        case 'j':case 'd':return session(m,s,k=='d');
        case 't':return paths(m,s);
        case 'm':return mounts(m,s);
        case 'f':return faults(m,s);
        default:return 253;
    }
}
