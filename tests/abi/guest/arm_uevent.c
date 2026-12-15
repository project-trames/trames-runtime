// SPDX-License-Identifier: GPL-3.0-or-later
#include "arm_probe.h"
struct address { unsigned family,port,groups; };
struct msg { void *name; word size; struct vector *vec; word n; void *control; word capacity; unsigned flags; };
struct filter { unsigned op,k; };
struct prog { word count; struct filter *ins; };
struct request { unsigned len; unsigned short type,flags; unsigned seq,port; char data[4]; };
static struct address kernel={16,0,0};
static char data[16384], out[16384];
#define openlink(p) call(198,16,3|NB|CE,p)
#define bind(fd,a) call(200,fd,a,12)
#define set(fd,l,k,x) six(208,fd,l,k,&(int){x},4,0)
#define get(fd,l,k,v) six(209,fd,l,k,v,&len,0)
#define receive(fd) four(207,fd,out,sizeof out,0)
#define send(fd,p,n,a) six(206,fd,p,n,0,a,12)
static long attach(long fd,struct filter *ins,int n){
    struct prog prog={n,ins};
    return six(208,fd,1,26,&prog,sizeof prog,0);
}
static int ports(void){
    int a=openlink(15),b=openlink(0),c=openlink(15),len=4,v=0;
    check(a>=0 && b>=0 && c>=0);
    check(!get(a,1,38,&v) && v==15 && !get(a,1,39,&v) && v==16);
    struct address addr={16,77889,0},name;
    check(!bind(a,&addr) && !bind(b,&addr) && bind(c,&addr)==-98);
    check(!bind(a,&addr) && bind(a,&kernel)==-22);
    long dup=call(23,a,0,0);
    check(dup>=0);
    closefd(a);
    check(bind(c,&addr)==-98);
    closefd(dup);
    check(!bind(c,&addr));
    len=12;
    check(!call(204,c,&name,&len) && name.port==addr.port);
    check(call(210,c,2,0)==-95 && call(201,c,1,0)==-95);
    struct { struct address a; char pad[116]; } storage={kernel,{0}};
    struct request noop={16,1,0,1,0,{0}};
    check(six(206,b,&noop,16,0,&storage,128)==16);
    return 0;
}
static int groups(void){
    int fd=openlink(15),len=0,v=0;
    check(fd>=0 && !get(fd,270,9,0) && !len);
    check(!set(fd,270,1,2) && !set(fd,270,1,2));
    check(!get(fd,270,9,0) && len==4);
    check(!get(fd,270,9,&v) && v==2);
    check(!set(fd,270,2,2) && !get(fd,270,9,&v) && v==0);
    check(set(fd,270,1,33)==-22 && set(fd,270,1,0)==-22);
    struct address addr={16,0,3};
    check(!bind(fd,&addr) && !get(fd,270,9,&v) && v==3);
    int opts[]={3,4,5,10,11,12};
    for(int i=0;i<6;i++){
        check(!set(fd,270,opts[i],1) && !get(fd,270,opts[i],&v) && v==1);
        check(!set(fd,270,opts[i],0) && !get(fd,270,opts[i],&v) && v==0);
    }
    check(set(fd,270,77,1)==-92);
    return 0;
}
static int filters(void){
    int fd=openlink(15),len=0;
    struct filter test[]={{0x30,0},{0x1000015,'x'},{6,4},{6,0}},copy[4]={0};
    check(fd>=0 && attach(fd,test,1)==-22 && !attach(fd,test,4));
    check(!get(fd,1,26,0) && len==4);
    len=3;
    check(get(fd,1,26,copy)==-22);
    len=4;
    check(!get(fd,1,26,copy) && copy[1].k=='x' && copy[2].k==4);
    check(!set(fd,1,27,0) && set(fd,1,27,0)==-2);
    check(!attach(fd,test,4) && !set(fd,1,44,1));
    check(set(fd,1,27,0)==-1 && set(fd,1,44,0)==-1 && attach(fd,test,4)==-1);
    return 0;
}
static int capacity(void){
    int a[300],p[2];
    for(int i=0;i<300;i++){
        a[i]=openlink(15);
        struct address addr={16,40000+i,0};
        check(a[i]>=0 && !bind(a[i],&addr));
    }
    check(!four(199,1,2|NB,0,p));
    struct {word len;int level,type,fd;} rights={20,1,1,a[0]};
    struct vector vec={data,1};
    struct msg msg={0,0,&vec,1,&rights,sizeof rights,0};
    for(int i=0;i<150;i++)check(call(211,p[0],&msg,0)==1);
    for(int i=0;i<300;i++)closefd(a[i]);
    struct address addr={16,40000,0};
    int fd=openlink(15);
    check(bind(fd,&addr)==-98);
    for(int i=0;i<150;i++)check(receive(p[1])==1);
    check(!bind(fd,&addr));
    return 0;
}
static int peer(void){
    int a=openlink(15),b=openlink(15),len=12;
    struct address aa={16,8101,0},bb={16,8102,0},zero={0},name;
    check(a>=0 && b>=0 && !bind(a,&aa) && !bind(b,&bb));
    check(!call(203,a,&bb,12) && !call(205,a,&name,&len) && name.port==bb.port);
    data[12000]='z';
    check(call(64,a,data,sizeof data)==sizeof data);
    check(six(207,b,out,4,34,&name,&len)==sizeof data && name.port==aa.port);
    check(receive(b)==sizeof data && out[12000]=='z');
    check(!call(203,a,&zero,2) && !call(205,a,&name,&len) && !name.port);
    struct filter test[]={{0x30,0},{0x1000015,'x'},{6,4},{6,0}};
    check(!attach(b,test,4));
    check(send(a,"abc",3,&bb)==3 && receive(b)==-11);
    check(send(a,"xyz123",6,&bb)==4 && receive(b)==4 && out[3]=='1');
    closefd(b);
    check(send(a,"x",1,&bb)==-111);
    return 0;
}
static int multicast(void){
    int a=openlink(15),b=openlink(15),c=openlink(15),len=12;
    struct address group={16,0,2},aa={16,45000,0},name;
    check(!bind(a,&aa) && !bind(b,&group) && !set(c,270,1,2));
    check(!set(b,1,16,1) && !set(b,270,3,1));
    check(send(a,"libudev",8,&group)==8);
    check(receive(c)==-11);
    check(!bind(c,&group));
    struct vector v={out,16};
    unsigned aux[16]={0};
    struct msg m={&name,12,&v,1,aux,sizeof aux,0};
    check(call(212,b,&m,2)==8 && m.capacity==56 && !m.flags);
    check(name.port==aa.port && name.groups==2 && aux[0]==20 && aux[2]==270 && aux[3]==3 && aux[4]==2);
    check(aux[6]==28 && aux[8]==1 && aux[9]==2 && aux[10]==(unsigned)call(172,0,0,0));
    m.capacity=8;
    check(call(212,b,&m,0)==8 && (m.flags&8));
    check(send(a,"z",1,&group)==1 && receive(c)==1);
    check(!set(c,270,2,2) && send(a,"z",1,&group)==1 && receive(c)==-11);
    check(six(207,b,out,1,0,&name,&len)==1 && name.groups==2);
    return 0;
}
static int pressure(void){
    int a=openlink(15),b=openlink(15),len=4,error=0;
    struct address group={16,0,2};
    check(!bind(b,&group) && !set(b,1,8,2048));
    for(int i=0;i<32;i++)check(send(a,data,512,&group)==512);
    check(!get(b,1,4,&error) && error==105);
    check(!set(b,270,5,1));
    for(int i=0;i<32;i++)check(send(a,data,512,&group)==512);
    check(!get(b,1,4,&error) && !error);
    return 0;
}
// The following two cases only run in a freshly booted Trames Guest.
static int synthetic(void){
    int fd=openlink(15),ep=call(20,0,0,0);
    struct address addr={16,0,1},name;
    struct event ev={1,42};
    check(!bind(fd,&addr) && !ctl(ep,1,fd,&ev));
    check(!six(40,"sysfs","a","sysfs",0,0,0));
    int seq=call(56,-100,"a/kernel/uevent_seqnum",0);
    int dev=call(56,-100,"a/devices/system/cpu/cpu0/uevent",2);
    check(seq>=0 && dev>=0 && call(63,seq,data,16)==2 && data[0]=='0');
    check(call(64,dev,"bad",3)==-22 && receive(fd)==-11);
    long child=call(220,17,0,0);
    if(!child){check(!later());return call(64,dev,"change\n",7)!=7;}
    check(wait(ep,&ev,1,2000)==1 && ev.data==42 && reap(child));
    int len=12;
    const char expect[]="change@/devices/system/cpu/cpu0\0ACTION=change\0DEVPATH=/devices/system/cpu/cpu0\0SUBSYSTEM=cpu\0SYNTH_UUID=0\0SEQNUM=1";
    check(six(207,fd,out,sizeof out,0,&name,&len)==sizeof expect && !name.port && name.groups==1);
    for(unsigned i=0;i<sizeof expect;i++)check(out[i]==expect[i]);
    check(!call(62,seq,0,0) && call(63,seq,data,16)==2 && data[0]=='1');
    check(!set(fd,270,2,1) && call(64,dev,"add",3)==3 && receive(fd)==-11);
    return 0;
}
static int injection(void){
    int a=openlink(15),b=openlink(15),len=12;
    struct request req={20,16,5,832,199,"hi!"};
    struct address addr={16,0,1},name;
    check(a>=0 && !bind(b,&addr));
    check(send(a,&req,20,&kernel)==20);
    check(six(207,b,out,sizeof out,0,&name,&len)==13 && !name.port && name.groups==1 && out[4]=='S');
    check(receive(a)==36 && out[16]==0);
    check(!set(a,270,10,1) && !call(146,65534,0,0));
    check(send(a,&req,20,&kernel)==20 && receive(a)==36 && out[16]==(char)-1);
    check(receive(b)==-11 && send(a,&req,20,&addr)==-1);
    return 0;
}
int main(int argc,char **argv){
    check(argc==2);
    switch(argv[1][0]){
        case 'p':return ports();
        case 'g':return groups();
        case 'f':return filters();
        case 'c':return capacity();
        case 'u':return peer();
        case 'm':return multicast();
        case 'o':return pressure();
        case 's':return synthetic();
        case 'i':return injection();
    }
    return 1;
}
