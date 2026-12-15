// SPDX-License-Identifier: GPL-3.0-or-later
#include "arm_probe.h"
extern int strcmp(const char *,const char *);
#define cwd -100
#define queue "q"
#define fifo(p) four(33,cwd,p,0010666,0)
#define open(p,f) four(56,cwd,p,f,0600)
#define remove(p) call(35,cwd,p,0)
#define link(a,b) six(37,cwd,a,cwd,b,0,0)
#define rename(a,b) four(38,cwd,a,cwd,b)
#define read(d,p,n) call(63,d,p,n)
#define write(d,p,n) call(64,d,p,n)
#define ctrl(d,op,arg) call(25,d,op,arg)
#define fork() call(220,17,0,0)
#define mount(s,t,k,f) six(40,s,t,k,f,0,0)
#define named(s) (!strcmp(name,s))
static word st[16],other[16];
static char data[8192];
static int count(int d){
    int n=-1;
    return call(29,d,0x541b,&n)?-1:n;
}
static int sample(int d,short mask){
    struct duration zero={0};
    struct pollfd p={d,mask,0};
    return six(73,&p,1,&zero,0,8,0)==(p.ready!=0)?p.ready:-1;
}
static int flags(void){
    check(fifo(queue)==-17 && open(queue,NB|1)==-6);
    check(open(queue,0x4000|NB)==-20 && open(queue,0xc2)==-17);
    check(open(queue,0x10000|1|NB)==-6 && open(queue,0x10000|NB)==-22);
    int path=open(queue,0x200000);
    check(path>=0 && open(queue,NB|1)==-6 && read(path,data,1)==-9);
    check(!call(80,path,st,0) && (st[2]&0177777)==0010640 && !st[6]);
    closefd(path);
    int r=open(queue,NB|CE);
    check(r>=0 && ctrl(r,1,0)==1 && read(r,data,1)==0 && !sample(r,1));
    int w=open(queue,NB|1);
    check(w>=0 && read(r,data,1)==-11 && write(r,data,1)==-9 && read(w,data,1)==-9);
    check(call(62,r,0,0)==-29 && four(67,r,data,1,0)==-29 && four(68,w,data,1,0)==-29);
    check(call(46,w,1,0)==-22 && call(82,w,0,0)==-22);
    check(!call(52,w,0600,0) && !call(80,r,other,0) && (other[2]&0777)==0600);
    check(!ctrl(w,4,0x10000|NB) && (ctrl(w,3,0)&0x10000));
    check(write(w,"abc",3)==3 && write(w,"def",3)==3);
    check(!ctrl(w,4,NB) && read(r,data,1)==1 && data[0]=='a');
    check(count(r)==3 && read(r,data,6)==3 && data[0]=='d' && data[2]=='f');
    check(!ctrl(r,4,0) && !(ctrl(r,3,0)&NB));
    closefd(w);
    check(read(r,data,1)==0 && (sample(r,1)&16));
    return 0;
}
static int rdwr(void){
    int d=open(queue,2|NB);
    check(d>=0 && read(d,data,1)==-11 && sample(d,5)==4);
    check(ctrl(d,1031,4096)==4096 && ctrl(d,1032,0)==4096);
    struct vector v[]={{"ab",2},{"c",1}};
    check(call(66,d,v,2)==3 && count(d)==3 && sample(d,5)==1);
    int second=open(queue,2|512|NB);
    check(second>=0 && count(second)==3);
    struct vector out[]={{data,1},{data+1,2}};
    check(call(65,second,out,2)==3 && data[0]=='a' && data[2]=='c');
    check(write(second,data,4096)==4096 && write(d,"!",1)==-11 && count(d)==4096);
    check(read(d,data,4096)==4096 && count(second)==0);
    check(write(d,"stale",5)==5 && !call(80,d,st,0) && st[6]==0);
    return 0;
}
static int events(void){
    int ep=call(20,0,0,0),r=open(queue,NB);
    struct event e={0x80000001,123},out;
    check(ep>=0 && r>=0 && !ctl(ep,1,r,&e) && wait(ep,&out,1,0)==0);
    int w=open(queue,1|NB);
    check(w>=0 && !wait(ep,&out,1,0) && write(w,"a",1)==1);
    check(wait(ep,&out,1,0)==1 && out.data==123 && out.mask==1 && !wait(ep,&out,1,0));
    closefd(w);
    check(wait(ep,&out,1,0)==1 && (out.mask&17)==17 && read(r,data,1)==1);
    check(sample(r,1)==16);
    w=open(queue,1|NB);
    check(w>=0 && sample(r,1)==0 && read(r,data,1)==-11);
    closefd(r);
    check((sample(w,4)&8)!=0);
    return 0;
}
static int aliases(void){
    check(!link(queue,"link"));
    int r=open(queue,NB);
    check(r>=0 && !rename("link","moved") && !remove(queue));
    int w=open("moved",1|NB);
    check(w>=0 && !call(80,r,st,0) && !call(80,w,other,0));
    check(st[0]==other[0] && st[1]==other[1] && (st[2]>>32)==1);
    check(write(w,"a",1)==1 && read(r,data,1)==1 && data[0]=='a');
    check(!remove("moved") && !call(80,w,st,0) && !(st[2]>>32));
    check(write(w,"b",1)==1 && read(r,data,1)==1 && data[0]=='b');
    return 0;
}
static int replace(void){
    int d=open(queue,2|NB);
    check(d>=0 && write(d,"a",1)==1 && !remove(queue) && !fifo(queue));
    check(open(queue,1|NB)==-6);
    int n=open(queue,NB|2);
    check(n>=0 && !count(n) && write(n,"b",1)==1);
    check(read(d,data,1)==1 && data[0]=='a' && read(n,data,1)==1 && data[0]=='b');
    return 0;
}
static int pair(int writer,int brief){
    long pid=fork();
    if(!pid){
        check(!later());
        int d=open(queue,writer?0:1);
        check(d>=0);
        if(!brief){
            if(writer){check(read(d,data,1)==1 && data[0]=='x');}
            else {check(write(d,"x",1)==1);}
        }
        closefd(d);
        return 0;
    }
    int d=open(queue,writer?1:0);
    check(pid>0 && d>=0);
    if(writer){check(write(d,"x",1)==1);}
    else if(!brief){check(read(d,data,1)==1 && data[0]=='x');}
    check(reap(pid));
    if(!writer)check(!read(d,data,1) && (sample(d,1)&16));
    return 0;
}
struct action {word handler,flags,restorer,mask;};
static volatile int seen;
static void handler(int signo){seen=signo;}
static int interrupted(int restart,int writer){
    struct action sa={(word)handler,restart?0x10000000:0,0,0};
    check(!four(134,10,&sa,0,8));
    long me=call(172,0,0,0),pid=fork();
    if(!pid){
        check(!later() && !later() && !call(129,me,10,0));
        if(restart){
            check(!later());
            int w=open(queue,1);
            check(w>=0 && write(w,"r",1)==1);
        }
        return 0;
    }
    int d=open(queue,writer?1:0);
    check(seen==10 && reap(pid));
    if(restart){check(d>=0 && read(d,data,1)==1 && data[0]=='r');}
    else {
        check(d==-4 && open(queue,NB|1)==-6);
        int r=open(queue,NB);
        check(r>=0 && !read(r,data,1));
    }
    return 0;
}
static int disconnect(void){
    int r=open(queue,NB),w=open(queue,NB|1),copy=call(23,r,0,0);
    check(r>=0 && w>=0 && copy>=0);
    closefd(r);
    check(write(w,"!",1)==1 && count(copy)==1);
    closefd(copy);
    word mask=1<<12;
    check(!four(135,0,&mask,0,8) && write(w,"!",1)==-32);
    struct duration zero={0};
    check(four(137,&mask,0,&zero,8)==13);
    return 0;
}
static int reuse(void){
    for(int i=0;i<75;i++){
        int d=open(queue,2|NB);
        check(d>=0 && read(d,data,1)==-11 && write(d,"!",1)==1);
        closefd(d);
        check(open(queue,NB|1)==-6);
    }
    return 0;
}
static int unlinked(void){
    check(!link(queue,"link"));
    long pid=fork();
    if(!pid){
        check(!later() && !remove(queue) && !fifo(queue));
        int w=open("link",1);
        check(w>=0 && write(w,"o",1)==1);
        return 0;
    }
    int r=open(queue,0);
    check(r>=0 && read(r,data,1)==1 && data[0]=='o' && reap(pid));
    check(open(queue,NB|1)==-6);
    return 0;
}
static char stack[16384] __attribute__((aligned(16)));
static int joined,gate[2];
extern long thread(word,void *,word,word,int *);
asm(".global thread\nthread:\n mov x8,#220\n svc 0\n cbz x0,peer\n ret\n");
__attribute__((used,noreturn)) static void peer(void){
    char byte;
    if(read(gate[0],&byte,1)!=1 || later())call(94,230,0,0);
    // A pending open reserves FD 5, but no endpoint is public. The
    // sibling's private copy can reuse that number without stealing it.
    if(ctrl(5,1,0)!=-9 || call(24,0,5,0)!=-16)call(94,231,0,0);
    if(call(97,1024,0,0) || call(23,0,0,0)!=5)call(94,232,0,0);
    int w=open(queue,NB|1);
    if(w!=6 || write(w,"!",1)!=1)call(94,233,0,0);
    call(93,0,0,0);
    __builtin_unreachable();
}
static int reservation(void){
    joined=1;
    check(!call(59,gate,0,0) && gate[0]==3 && gate[1]==4);
    check(thread(0x210f00,stack+sizeof stack,0,0,&joined)>0);
    check(write(gate[1],"g",1)==1);
    int r=open(queue,CE);
    check(r==5 && ctrl(r,1,0)==1 && read(r,data,1)==1 && data[0]=='!');
    for(int i=0;i<100 && __atomic_load_n(&joined,__ATOMIC_ACQUIRE);i++)later();
    check(!joined && !read(r,data,1));
    return 0;
}
static int special(const char *name){
    if(named("archive")){
        int r=open("/queue",NB);
        check(r>=0 && open("/queue",NB|1)>=0 && read(r,data,1)==-11);
        return 0;
    }
    check(!mount("tmpfs","/a","tmpfs",0) && !fifo("/a/q"));
    if(named("permissions")){
        int d=open("/a/q",2|NB);
        check(d>=0 && !call(52,d,0,0) && !call(146,65534,65534,65534));
        check(open("/a/q",NB)==-13 && open("/a/q",NB|1)==-13 && open("/a/q",2)==-13);
        check(write(d,"x",1)==1 && read(d,data,1)==1);
        return 0;
    }
    if(named("readonly")){
        check(!mount(0,"/a",0,4096|32|1));
        check(fifo("/a/other")==-30 && call(48,cwd,"/a/q",2)==0);
        int d=open("/a/q",2|NB);
        check(d>=0 && write(d,"x",1)==1 && read(d,data,1)==1);
        return 0;
    }
    if(named("notify")){
        int in=call(26,NB,0,0);
        check(in>=0 && call(27,in,"/a/q",43)>=0);
        int d=open("/a/q",2|NB);
        check(d>=0 && write(d,"x",1)==1 && read(d,data,1)==1);
        closefd(d);
        unsigned events[16];
        check(read(in,events,sizeof(events))==64);
        check(events[1]==32 && events[5]==2 && events[9]==1 && events[13]==8);
        return 0;
    }
    int r=open("/a/q",NB);
    check(r>=0);
    if(named("namespace")){
        long pid=call(220,0x20011,0,0);
        if(!pid){
            int w=open("/a/q",1|NB);
            check(w>=0 && write(w,"n",1)==1);
            return 0;
        }
        check(reap(pid) && read(r,data,1)==1 && data[0]=='n');
        return 0;
    }
    check(named("bind") && !mount("/a","/b",0,4096));
    int w=open("/b/q",NB|1);
    check(w>=0 && write(w,"x",1)==1 && read(r,data,1)==1);
    check(!mount("tmpfs","/b","tmpfs",0) && !fifo("/b/q") && open("/b/q",NB|1)==-6);
    return 0;
}
int main(int argc,char **argv){
    if(argc!=3)return 251;
    call(166,0027,0,0);
    const char *name=argv[2];
    if(argv[1][0]=='s')return special(name);
    if(argv[1][0]=='r'){
        check(!mount("tmpfs","/a","tmpfs",0) && !call(49,"/a",0,0));
    }else if(argv[1][0]=='d'){
        check(!call(49,"/tmp",0,0));
        if(named("reopen")){
            int d=open(queue,2|NB);
            check(d>=0 && !call(80,d,st,0) && (st[2]&0177777)==0010640);
            check(!count(d) && read(d,data,1)==-11 && !remove(queue));
            return 0;
        }
    }
    check(!fifo(queue));
    if(named("reservation"))return reservation();
    if(named("flags"))return flags();
    if(named("rdwr"))return rdwr();
    if(named("events"))return events();
    if(named("alias"))return aliases();
    if(named("replace"))return replace();
    if(named("reader"))return pair(0,0);
    if(named("writer"))return pair(1,0);
    if(named("short"))return pair(0,1);
    if(named("interrupt"))return interrupted(0,0);
    if(named("blocked"))return interrupted(0,1);
    if(named("restart"))return interrupted(1,0);
    if(named("disconnect"))return disconnect();
    if(named("reuse"))return reuse();
    if(named("unlink"))return unlinked();
    return 252;
}
