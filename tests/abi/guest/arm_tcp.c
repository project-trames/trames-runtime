// SPDX-License-Identifier: GPL-3.0-or-later
// Run the same socket ABI probes on Linux and the isolated Guest.
#include "arm_probe.h"
struct address { unsigned short family, port; unsigned char ip[24]; };
static struct address local(int family){
    struct address a={.family=family};
    if(family==2){a.ip[0]=127;a.ip[3]=1;}else a.ip[19]=1;
    return a;
}
#define size(a) ((a).family==2?16:28)
#define tcp(f) call(198,f,1,6)
#define nb(f) call(198,f,NB|1,0)
#define bind(s,a) call(200,s,&a,size(a))
#define listen(s,n) call(201,s,n,0)
#define connect(s,a) call(203,s,&a,size(a))
#define accept(s) call(202,s,0,0)
#define peer(s,a,n) call(205,s,&a,&n)
#define name(s,a,n) call(204,s,&a,&n)
#define put(s,p,n) call(64,s,p,n)
#define get(s,p,n) call(63,s,p,n)
#define set(s,l,k,v) six(208,s,l,k,&(int){v},4,0)
static int opt(int s,int level,int key){
    int v=-1,n=4;
    return six(209,s,level,key,&v,&n,0)||n!=4?-1:v;
}
static int same(struct address a,struct address b){
    if(a.family!=b.family||a.port!=b.port)return 0;
    for(int i=0;i<size(a)-4;i++)if(a.ip[i]!=b.ip[i])return 0;
    return 1;
}
static int streams(int family){
    struct address a=local(family),b={0},c={0};
    int n=28,s=tcp(family),fd=nb(family);
    check(s>=0 && fd>=0 && opt(s,1,39)==family && opt(s,1,38)==6);
    check(!bind(s,a) && !name(s,a,n) && n==size(a) && a.port);
    check(!listen(s,3) && opt(s,1,30)==1);
    long ep=call(20,0,0,0);
    struct event ev={1,23};
    check(ep>=0 && !ctl(ep,1,s,&ev));
    check(connect(fd,a)==-115);
    check(wait(ep,&ev,1,1000)==1 && ev.data==23 && (ev.mask&1));
    check(!opt(fd,1,4));
    struct address from={0};
    long r=four(242,s,&from,&n,NB|CE);
    check(r>=0 && n==size(a) && call(25,r,1,0)==1 && (call(25,r,3,0)&NB));
    check(!peer(fd,b,n) && same(a,b));
    check(!name(fd,c,n) && c.port && same(c,from));
    check(!peer(r,b,n) && same(b,c) && !name(r,b,n) && same(b,a));
    n=2; b.port=0;
    check(!name(fd,b,n) && n==size(a) && b.family==family && !b.port);
    char buf[8]={0};
    check(get(r,buf,1)==-11);
    struct vector v[]={{"abc",3},{"XYZ",3}};
    check(call(66,fd,v,2)==6);
    check(six(207,r,buf,4,2,&b,&n)==4 && buf[0]=='a' && buf[3]=='X' && !n);
    check(get(r,buf,6)==6 && buf[5]=='Z');
    check(!call(210,fd,1,0));
    check(get(r,buf,1)==0 && put(r,"z",1)==1);
    check(six(206,fd,"x",1,0x4000,0,0)==-32);
    check(get(fd,buf,1)==1 && buf[0]=='z');
    closefd(r); closefd(s); closefd(fd); closefd(ep);
    return 0;
}
static int dual(void){
    int s=tcp(10), c=tcp(2), n=28;
    struct address a={.family=10},b=local(2),p={0};
    check(!set(s,41,26,0) && !bind(s,a) && !name(s,a,n) && a.port);
    check(!listen(s,1));
    b.port=a.port;
    check(!connect(c,b));
    long r=call(202,s,&p,&n);
    check(r>=0 && p.family==10 && p.ip[14]==255 && p.ip[15]==255 && p.ip[16]==127 && p.ip[19]==1);
    check(!name(r,p,n) && p.port==b.port && p.ip[15]==255 && p.ip[16]==127);
    char ch;
    check(put(r,"a",1)==1 && get(c,&ch,1)==1 && ch=='a');
    return 0;
}
static int only(void){
    int s=tcp(10),c=tcp(2),n=28;
    struct address a={.family=10},b=local(2);
    check(!set(s,41,26,1) && opt(s,41,26)==1);
    check(!bind(s,a) && !name(s,a,n));
    check(set(s,41,26,0)==-22);
    b.port=a.port;
    check(!bind(c,b) && !listen(s,0) && !listen(c,0));
    return 0;
}
static int refused(void){
    int s=tcp(2), c=nb(2), n=28;
    struct address a=local(2);
    check(!bind(s,a) && !name(s,a,n));
    check(connect(c,a)==-115);
    struct pollfd p={c,4,0};
    struct duration timeout={1,0};
    check(six(73,&p,1,&timeout,0,8,0)==1 && (p.ready&12)==12);
    check(opt(c,1,4)==111 && !opt(c,1,4) && peer(c,a,n)==-107);
    closefd(c); c=tcp(2);
    check(connect(c,a)==-111);
    return 0;
}
static int options(void){
    int s=tcp(2), c=tcp(2), n=28;
    struct address a=local(2);
    check(!set(s,6,1,1) && !set(s,1,9,1));
    check(!set(s,6,4,8) && !set(s,6,5,4) && !set(s,6,6,3));
    check(set(s,6,4,0)==-22 && set(s,6,6,128)==-22);
    check(!bind(s,a) && !name(s,a,n) && !listen(s,1));
    check(!connect(c,a));
    int r=accept(s);
    check(r>=0 && opt(r,6,1)==1 && opt(r,1,9)==1 && opt(r,6,4)==8);
    check(opt(r,6,5)==4 && opt(r,6,6)==3 && opt(r,1,30)==0);
    check(!set(s,6,1,0) && opt(r,6,1)==1 && opt(s,6,1)==0);
    return 0;
}
static int rebind(void){
    int s=tcp(2), c=tcp(2), n=28;
    struct address a=local(2);
    check(!bind(s,a) && !name(s,a,n) && !listen(s,1));
    long d=call(23,s,0,0);check(d>=0);
    closefd(s);check(bind(c,a)==-98);
    closefd(d);check(!bind(c,a));
    closefd(c);
    s=tcp(2); c=tcp(2);
    check(!set(s,1,2,1) && !set(c,1,2,1));
    check(!bind(s,a) && !bind(c,a) && !listen(s,2));
    check(listen(c,1)==-98);
    return 0;
}
static int pending(void){
    int s=tcp(2), n=28;
    struct address a=local(2);
    check(!bind(s,a) && !name(s,a,n) && !listen(s,0));
    long kid=call(220,17,0,0);check(kid>=0);
    if(!kid){
        closefd(s);
        int a1=tcp(2),a2=tcp(2);
        check(!connect(a1,a) && put(a1,"1",1)==1);
        check(!connect(a2,a) && put(a2,"2",1)==1);
        return 0;
    }
    check(!later());
    for(int i=0;i<2;i++){
        int r=accept(s); char ch;
        check(r>=0 && get(r,&ch,1)==1 && ch=='1'+i);
        closefd(r);
    }
    check(reap(kid));
    return 0;
}
static int pressure(void){
    int s=tcp(2), n=28;
    struct address a=local(2);
    check(!bind(s,a) && !name(s,a,n) && !listen(s,1));
    long kid=call(220,17,0,0);check(kid>=0);
    static unsigned char block[16384];
    if(!kid){
        closefd(s);
        int c=tcp(2);
        check(!connect(c,a));
        for(int i=0;i<64;i++){
            for(word j=0;j<sizeof block;j++)block[j]=i+j;
            check(put(c,block,sizeof block)==sizeof block);
        }
        return 0;
    }
    int r=accept(s);
    check(r>=0);
    for(int i=0;i<64;i++){
        check(six(207,r,block,sizeof block,256,0,0)==sizeof block);
        for(word j=0;j<sizeof block;j++)check(block[j]==(unsigned char)(i+j));
    }
    check(!get(r,block,1) && reap(kid));
    return 0;
}
static int tuple(void){
    int s=tcp(2),c=tcp(2),d=tcp(2),n=28;
    struct address a=local(2),b=local(2);
    check(!bind(s,a) && !name(s,a,n) && !listen(s,2));
    check(!set(c,1,2,1) && !set(d,1,2,1));
    check(!bind(c,b) && !name(c,b,n) && !bind(d,b));
    check(!connect(c,a) && accept(s)>=0);
    check(connect(d,a)==-99);
    return 0;
}
static int half(void){
    int s=tcp(2), c=tcp(2), n=28;
    struct address a=local(2);
    check(!bind(s,a) && !name(s,a,n) && !listen(s,1));
    check(!connect(c,a));
    int r=accept(s);char ch;
    check(r>=0 && !call(210,c,0,0) && !get(c,&ch,1));
    check(put(r,"x",1)==1 && put(c,"y",1)==1 && get(r,&ch,1)==1 && ch=='y');
    return 0;
}
static int reset(void){
    int s=tcp(2), c=tcp(2), n=28;
    struct address a=local(2);
    check(!bind(s,a) && !name(s,a,n) && !listen(s,1));
    check(!connect(c,a));
    int r=accept(s), linger[]={1,0};
    check(r>=0 && !six(208,r,1,13,linger,8,0));
    closefd(r);
    char ch;
    check(get(c,&ch,1)==-104);
    return 0;
}
static int mapped(void){
    int s=tcp(2), c=tcp(10), n=28;
    struct address a=local(2), b=local(10), p={0};
    check(!bind(s,a) && !name(s,a,n) && !listen(s,1));
    b.port=a.port; b.ip[14]=b.ip[15]=255; b.ip[16]=127;
    check(!set(c,41,26,0) && !connect(c,b));
    n=28;
    check(accept(s)>=0 && !peer(c,p,n) && same(b,p));
    return 0;
}
// Guest only. Do not route any validation traffic off the machine.
static int isolated(void){
    int s=tcp(2),c=nb(2), d=nb(2),n=28;
    struct address a=local(2);
    a.ip[0]=192;a.ip[2]=2;
    check(bind(s,a)==-99 && connect(c,a)==-101);
    a=local(2);
    check(!bind(s,a) && !name(s,a,n) && !listen(s,0));
    check(connect(c,a)==-115 && connect(d,a)==-115 && connect(d,a)==-114);
    closefd(s);
    // A real SYN retry need not finish synchronously with listener close.
    struct pollfd fds[2]={{d,4,0},{c,4,0}};
    for(int i=0;i<2;i++){
        struct duration end={5,0};
        check(six(73,&fds[i],1,&end,0,8,0)==1);
        check(fds[i].ready&8);
    }
    check(opt(d,1,4)==111 && opt(c,1,4)==104);
    // A new network namespace has no route, even to loopback.
    check(!call(97,0x40000000,0,0));
    int offline=nb(2);
    check(offline>=0 && connect(offline,a)==-101);
    return 0;
}
int main(int argc,char **argv){
    check(argc==2);
    switch(argv[1][0]){
        case 't':return tuple();
        case 'h':return half();
        case 'z':return reset();
        case 'm':return mapped();
        case 'i':return isolated();
        case '4':return streams(2);
        case '6':return streams(10);
        case 'd':return dual();
        case 'o':return only();
        case 'r':return refused();
        case 'k':return options();
        case 'b':return rebind();
        case 'p':return pending();
        case 's':return pressure();
    }
    return 1;
}
