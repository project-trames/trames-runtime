// SPDX-License-Identifier: GPL-3.0-or-later
#include "arm_probe.h"
#define create(kind) call(198,1,kind,0)
#define pair(kind,p) check(four(199,1,kind,0,p)==0)
#define get(fd,k,v,len) six(209,fd,1,k,v,len,0)
#define set(fd,k,v,len) six(208,fd,1,k,v,len,0)
#define send(fd,b,n,f) four(206,fd,b,n,f)
#define receive(fd,b,n,f) four(207,fd,b,n,f)
struct msg { void *name; word size; struct vector *vec; word n; void *control; word capacity; unsigned flags; };
struct rights { word len; int level,type,fd; };
struct cred { word len; int level,type,pid,uid,gid; };
static const char name[]={1,0,0,'t','r',0,'m',0};
static char data[24576],out[24576];

static int pathname(int store){
    // Native runs in an empty private directory. The launch archive is
    // read-only and supplies an empty tmp mountpoint. A store run uses it
    // directly to exercise deferred publication after the inode commit.
    if(!store){
        long r=call(34,-100,"work",0700);
        if(r==-30){
            check(!six(40,"tmpfs","tmp","tmpfs",0,0,0));
            check(!call(49,"tmp",0,0));
        }else{
            check(!r&&!call(49,"work",0,0));
        }
    }else check(!call(49,"tmp",0,0));
    const char path[]={1,0,'s',0},alias[]={1,0,'h',0};
    long first=create(2),second=create(2),client=create(2);
    check(first>=0&&second>=0&&client>=0);
    check(!call(200,first,path,sizeof path));
    check(!six(37,-100,"s",-100,"h",0,0));
    check(!call(35,-100,"s",0));
    check(!call(200,second,path,sizeof path));
    check(six(206,client,"a",1,0,alias,sizeof alias)==1);
    check(six(206,client,"b",1,0,path,sizeof path)==1);
    check(receive(first,out,1,64)==1&&out[0]=='a');
    check(receive(second,out,1,64)==1&&out[0]=='b');
    closefd(first);
    check(six(206,client,"c",1,0,alias,sizeof alias)==-111);
    check(six(206,client,"d",1,0,path,sizeof path)==1);
    check(receive(second,out,1,64)==1&&out[0]=='d');
    closefd(second);closefd(client);
    return 0;
}
static int registry(void){
    unsigned char exact[110]={1,0,0,'t','m','s',0,1};
    int first=create(2),shorter=create(2),other=create(1),next=create(2);
    check(first>=0&&shorter>=0&&other>=0&&next>=0);
    check(!call(200,first,exact,sizeof exact));
    check(!call(200,shorter,exact,sizeof exact-1));
    check(!call(200,other,exact,sizeof exact));
    check(call(200,next,exact,sizeof exact)==-98);
    closefd(first);
    check(!call(200,next,exact,sizeof exact));
    int fds[96];
    unsigned char names[96][8];
    for(int i=0;i<96;i++){
        fds[i]=create(2);
        check(fds[i]>=0&&!call(200,fds[i],exact,2));
        unsigned len=8;
        check(!call(204,fds[i],names[i],&len)&&len==8);
        check(names[i][0]==1&&!names[i][1]&&!names[i][2]);
        for(int j=0;j<i;j++){
            int k=3;
            while(k<8&&names[i][k]==names[j][k])k++;
            check(k<8);
        }
    }
    for(int i=0;i<96;i+=2){
        closefd(fds[i]);
        fds[i]=create(2);
        check(fds[i]>=0&&!call(200,fds[i],names[i],8));
    }
    for(int i=95;i>=0;i--){
        check(six(206,next,"x",1,0,names[i],8)==1);
        check(receive(fds[i],out,1,64)==1&&out[0]=='x');
        closefd(fds[i]);
    }
    closefd(next);closefd(other);closefd(shorter);
    return 0;
}
static int basics(void){
    int p[2],v=-1,len=4;
    check(call(198,1,1,42)==-93);
    check(call(198,1,4,42)==-93);
    check(call(198,1,4,0)==-94);
    check(call(198,1,11,0)==-22);
    check(call(198,999,16,0)==-22);
    check(call(198,2,1,-1)==-22);
    check(four(199,2,2,0,p)==-95);
    check(four(199,16,2,0,p)==-95);
    pair(3|NB|CE,p);
    for(int i=0;i<2;i++){
        check(get(p[i],3,&v,&len)==0 && v==2);
        check(call(25,p[i],1,0)==1 && (call(25,p[i],3,0)&NB));
        check(send(p[i],"raw",3,0)==3 && receive(p[1-i],out,1,0)==1 && out[0]=='r');
        check(receive(p[1-i],out,8,0)==-11);
    }
    closefd(p[0]);
    closefd(p[1]);
    check(four(199,1,1,0,-1)==-14);
    pair(1|NB|CE,p);
    check(p[0]==3 && p[1]==4 && call(25,3,1,0)==1 && (call(25,3,3,0)&NB));
    check(get(3,3,&v,&len)==0 && len==4 && v==1);
    check(get(3,39,&v,&len)==0 && v==1);
    check(get(3,38,&v,&len)==0 && v==0);
    check(get(3,4,&v,&len)==0 && v==0);
    check(get(3,0x1234,&v,&len)==-92);
    check(call(204,3,out,&len)==0 && len==2 && out[0]==1);
    check(call(205,4,out,&len)==0 && len==2);
    check(receive(3,out,1,0)==-11);
    check(send(4,"xyz",3,0)==3 && receive(3,out,1,2)==1 && out[0]=='x');
    check(call(29,3,0x541b,&v)==0 && v==3);
    check(call(63,3,out,8)==3 && out[2]=='z');
    check(call(210,4,4,0)==-22 && call(210,4,1,0)==0);
    check(call(63,3,out,8)==0 && send(4,"z",1,0x4000)==-32);
    check(call(64,3,"a",1)==1 && receive(4,out,1,0)==1);
    word meta[16];
    check(call(80,3,meta,0)==0 && (meta[2]&0170000)==0140000);
    check(call(62,3,0,0)==-29 && call(204,1,out,&len)==-88);
    return 0;
}

static int server(int kind){
    long listener=create(kind);
    check(listener==3);
    check(call(200,listener,name,sizeof name)==0);
    long extra=create(kind);
    check(call(200,extra,name,sizeof name)==-98);
    closefd(extra);
    check(call(201,listener,2,0)==0);
    long child=call(220,17,0,0);
    if(!child){
        closefd(listener);
        long client=create(kind);
        check(client>=0 && !later());
        check(call(203,client,name,sizeof name)==0);
        int len=3;
        check(call(205,client,out,&len)==0 && len==sizeof name && out[0]==1);
        check(send(client,"42",2,0)==2);
        check(receive(client,out,2,0x100)==2 && out[1]=='K');
        return 0;
    }
    int len=16;
    long fd=four(242,listener,out,&len,NB|CE);
    check(fd>=0 && len==2 && call(25,fd,1,0)==1 && (call(25,fd,3,0)&NB));
    int peer[3];len=12;
    check(get(fd,17,peer,&len)==0 && len==12 && peer[0]==child);
    check(call(25,fd,4,0)==0);
    check(call(63,fd,out,2)==2 && out[1]=='2');
    check(send(fd,"OK",2,0)==2 && reap(child));
    check(call(63,fd,out,1)==0);
    closefd(fd);
    closefd(listener);
    extra=create(kind);
    check(call(203,extra,name,sizeof name)==-111);
    check(call(200,extra,name,sizeof name)==0);
    return 0;
}

static int backlog(void){
    long s=create(1|NB),a=create(1),b=create(1|NB);
    check(s>=0 && !call(200,s,name,sizeof name) && !call(201,s,0,0));
    check(call(202,s,0,0)==-11);
    check(!call(203,a,name,sizeof name));
    check(call(203,b,name,sizeof name)==-11);
    long c=call(202,s,0,0);
    check(c>=0 && !(call(25,c,3,0)&NB));
    check(!call(203,b,name,sizeof name) && call(202,s,0,0)>=0);
    check(call(203,a,name,sizeof name)==-106);
    check(!call(201,s,2,0));
    long clients[4];
    for(int i=0;i<4;i++){
        clients[i]=create(1|NB);
        check(clients[i]>=0);
        if(i<3){
            char tag='0'+i;
            check(!call(203,clients[i],name,sizeof name));
            check(send(clients[i],&tag,1,0)==1);
        }
    }
    check(call(203,clients[3],name,sizeof name)==-11);
    check(!call(201,s,0,0));
    struct pollfd event={s,0x41,0};
    word zero[2]={0};
    for(int i=0;i<3;i++){
        check(six(73,&event,1,zero,0,8,0)==1 && (event.ready&0x41)==0x41);
        check(call(203,clients[3],name,sizeof name)==-11);
        long accepted=call(202,s,0,0);
        check(accepted>=0 && receive(accepted,out,1,64)==1 && out[0]=='0'+i);
        closefd(accepted);
    }
    check(!six(73,&event,1,zero,0,8,0));
    check(!call(203,clients[3],name,sizeof name));
    check(call(202,s,0,0)>=0);
    return 0;
}

static int datagram(void){
    int a=create(2|NB),b=create(2|NB),len=32;
    char own[32],src[32];
    check(!call(200,a,name,2) && !call(204,a,own,&len) && len==8 && own[2]==0);
    check(!call(200,b,name,sizeof name));
    check(six(206,a,"hello",5,0,name,sizeof name)==5);
    check(six(207,b,out,3,0x22,src,&len)==5 && len==8 && src[7]==own[7]);
    check(call(63,b,out,3)==3 && out[2]=='l' && call(63,b,out,3)==-11);
    check(!call(203,b,src,len));
    check(send(b,"",0,0)==0 && receive(a,out,1,0)==0);
    check(send(b,"x",1,0)==1 && receive(a,out,1,0)==1 && out[0]=='x');
    check(call(203,b,"\0\0",2)==0 && call(205,b,out,&len)==-107);
    check(send(b,"z",1,0)==-107);
    return 0;
}

static int packet(int kind){
    int p[2];
    pair(kind|NB,p);
    struct vector v[2]={{"ab",2},{"cd",2}};
    check(call(66,p[0],v,2)==4);
    v[0].at=out;v[1].at=out+8;v[1].len=1;
    struct msg m={0,0,v,2,0,0,0};
    check(call(212,p[1],&m,0)==3 && out[8]=='c' && (m.flags&32));
    check(call(65,p[1],v,2)==-11);
    check(send(p[1],"",0,0)==0 && receive(p[0],out,1,0)==0);
    return 0;
}

static int rights(void){
    int p[2],q[2];
    pair(1,p);
    check(!call(59,q,0,0));
    struct vector v={data,1};
    struct rights r={20,1,1,q[1]};
    struct msg m={0,0,&v,1,&r,sizeof r,0};
    check(call(211,p[0],&m,0)==1);
    closefd(q[1]);
    check(call(212,p[1],&m,0x40000002)==1 && call(25,r.fd,1,0)==1);
    closefd(r.fd);
    check(call(212,p[1],&m,0)==1 && call(25,r.fd,1,0)==0);
    check(call(64,r.fd,"Q",1)==1 && call(63,q[0],out,1)==1 && out[0]=='Q');
    closefd(r.fd);
    check(call(63,q[0],out,1)==0 && call(211,p[0],&m,0)==-9);
    r.fd=q[0];
    check(call(211,p[0],&m,0)==1);
    m.capacity=0;
    check(call(212,p[1],&m,0)==1 && (m.flags&8));
    return 0;
}

static int credentials(void){
    int p[2],on=1;
    pair(2,p);
    struct vector v={out,1};
    struct cred c;
    struct msg m={0,0,&v,1,&c,sizeof c,0};
    check(!set(p[0],16,&on,4));
    check(call(64,p[1],"y",1)==1);
    check(call(212,p[0],&m,0)==1 && c.len==28 && c.type==2 && c.level==1);
    check(c.pid==call(172,0,0,0) && c.uid==call(174,0,0,0) && c.gid==call(176,0,0,0));
    check(call(211,p[1],&m,0)==1 && call(212,p[0],&m,0)==1);
    return 0;
}

static int flow(void){
    int p[2];
    pair(1,p);
    int limit=2048;
    check(set(p[1],7,&limit,4)==0);
    long child=call(220,17,0,0);
    if(!child){
        closefd(p[0]);
        for(unsigned i=0;i<sizeof data;i++) data[i]=(char)(i*13);
        check(call(64,p[1],data,sizeof data)==sizeof data);
        return 0;
    }
    closefd(p[1]);
    check(receive(p[0],out,sizeof out,0x100)==sizeof out);
    for(unsigned i=0;i<sizeof out;i++) check(out[i]==(char)(i*13));
    check(reap(child));
    return 0;
}

static int timed(void){
    int p[2],len=16;
    pair(1,p);
    struct duration t={0,10000},result;
    check(!set(p[0],20,&t,16) && !get(p[0],20,&result,&len));
    check(result.sec==0 && result.sub>=10000);
    check(receive(p[0],out,1,0)==-11);
    struct pollfd fd={p[0],0x2001,0};
    check(call(210,p[1],1,0)==0);
    check(six(73,&fd,1,&t,0,8,0)==1 && (fd.ready&0x2001)==0x2001);
    return 0;
}

static int counters(void){
    word n=0;
    int fd=call(19,2,NB|CE|1,0);
    check(fd>=0 && call(25,fd,1,0)==1);
    check(call(63,fd,&n,8)==8 && n==1 && call(63,fd,&n,8)==8 && call(63,fd,&n,8)==-11);
    n=~0UL;
    check(call(64,fd,&n,8)==-22 && call(64,fd,&n,7)==-22);
    n--;
    check(call(64,fd,&n,8)==8);
    n=1;
    check(call(64,fd,&n,8)==-11 && call(63,fd,&n,8)==8 && call(64,fd,&n,8)==8);
    return 0;
}
static int multiplex(void){
    int ep=call(20,CE,0,0),fd=call(19,0,NB,0),p[2];
    pair(1,p);
    struct event e={0x80000001,0x123456789abcdef0UL},r[2];
    check(ep>=0 && fd>=0 && ctl(ep,1,fd,&e)==0 && ctl(ep,1,fd,&e)==-17);
    e.mask=0x40000001;e.data=37;
    check(!ctl(ep,1,p[0],&e));
    check(wait(ep,r,2,0)==0 && wait(ep,r,0,0)==-22);
    long child=call(220,17,0,0);
    word one=1;
    if(!child){
        check(!later() && call(64,fd,&one,8)==8);
        return 0;
    }
    check(wait(ep,r,2,500)==1 && r[0].data==0x123456789abcdef0UL && (r[0].mask&1));
    check(reap(child) && wait(ep,r,2,0)==0);
    check(call(64,fd,&one,8)==8 && wait(ep,r,2,0)==1 && call(63,fd,&one,8)==8 && one==2);
    check(call(64,p[1],"A",1)==1 && wait(ep,r,2,0)==1 && r[0].data==37);
    check(wait(ep,r,2,0)==0 && ctl(ep,3,p[0],&e)==0 && wait(ep,r,2,0)==1);
    check(ctl(ep,2,p[0],0)==0 && ctl(ep,2,p[0],0)==-2);
    struct duration ts={0,1000000};
    check(six(441,ep,r,2,&ts,0,8)==0);
    return 0;
}
static int lifetime(void){
    int p[2];
    check(!call(59,p,0,0));
    int ep=call(20,0,0,0),copy=call(23,p[0],0,0);
    struct event e={1,91},r;
    check(ctl(ep,1,p[0],&e)==0);
    closefd(p[0]);
    int next=call(19,0,NB,0);
    check(next==p[0] && ctl(ep,2,next,0)==-2);
    check(call(64,p[1],"a",1)==1 && wait(ep,&r,1,0)==1 && r.data==91);
    closefd(copy);
    check(wait(ep,&r,1,0)==0);
    int nested=call(20,0,0,0);
    check(!ctl(nested,1,ep,&e) && ctl(ep,1,nested,&e)==-40 && ctl(ep,1,ep,&e)==-22);
    check(!ctl(ep,1,next,&e));
    word one=1;
    check(call(64,next,&one,8)==8 && wait(nested,&r,1,0)==1 && wait(ep,&r,1,0)==1);
    return 0;
}
static int pressure(void){
    int p[12][2];
    for(int i=0;i<12;i++){
        pair(1,p[i]);
        data[0]=i;
        check(call(64,p[i][1],data,6000)==6000 && call(64,p[i][0],data,6000)==6000);
    }
    for(int i=11;i>=0;i--){
        for(int k=0;k<2;k++) check(call(63,p[i][k],out,6000)==6000 && out[0]==i);
        closefd(p[i][0]);closefd(p[i][1]);
    }
    return 0;
}
static int poll_wait(void){
    int p[2];
    pair(1,p);
    long child=call(220,17,0,0);
    if(!child){
        closefd(p[0]);
        check(!later() && call(64,p[1],"p",1)==1);
        return 0;
    }
    closefd(p[1]);
    struct pollfd f={p[0],1,0};
    check(six(73,&f,1,0,0,8,0)==1 && (f.ready&1));
    check(call(63,p[0],out,1)==1 && out[0]=='p' && reap(child));
    check(six(73,&f,1,0,0,8,0)==1 && (f.ready&16));
    return 0;
}


static volatile int caught;
static void handler(int sig){ caught=sig; }
static int interrupt(int restart){
    word action[]={(word)handler,restart?0x10000000:0,0,0};
    check(four(134,10,action,0,8)==0);
    int p[2];
    pair(1,p);
    if(restart==2){
        struct duration timeout={1,0};
        check(set(p[1],20,&timeout,16)==0);
    }
    long parent=call(172,0,0,0),child=call(220,17,0,0);
    if(!child){
        check(!later() && call(129,parent,10,0)==0);
        if(restart==1) check(!later() && send(p[0],"s",1,0)==1);
        return 0;
    }
    check(receive(p[1],out,1,0)==(restart==1?1:-4) && caught==10 && reap(child));
    if(restart==1) check(out[0]=='s');
    closefd(p[0]);
    action[1]=0;
    check(four(134,13,action,0,8)==0);
    check(send(p[1],"x",1,0x4000)==-32 && caught==10);
    check(call(64,p[1],"x",1)==-32 && caught==13);
    return 0;
}

static int errors(void){
    int p[2];
    pair(1|NB,p);
    check(send(p[0],-1,1,0)==-14 && receive(p[1],out,1,0)==-11);
    check(send(p[0],"z",1,0)==1 && receive(p[1],-1,1,0)==-14 && receive(p[1],out,1,0)==1);
    check(call(211,p[1],-1,0)==-14 && call(212,p[0],-1,0)==-14);
    check(call(200,p[1],name,111)==-22);
    int ep=call(20,0,0,0);
    struct event e={0x40000001,42};
    check(ctl(ep,1,p[0],-1)==-14 && !ctl(ep,1,p[0],&e));
    check(send(p[1],"x",1,0)==1);
    check(wait(ep,-1,1,0)==-14 && wait(ep,&e,1,0)==1 && e.data==42);
    check(six(22,ep,&e,1,0,-1,8)==-14 && six(22,ep,&e,1,0,out,4)==-22);
    int fd=create(1);
    const char missing[]="\1\0/var/run/trames-no-such-server";
    check(call(203,fd,missing,sizeof missing)==-2);
    return 0;
}
static int pass_socket(void){
    int p[2],q[2];
    pair(1,p);pair(1,q);
    struct vector v={data,1};
    struct rights r={20,1,1,q[1]};
    struct msg m={0,0,&v,1,&r,sizeof r,0};
    check(call(211,p[0],&m,0)==1);
    closefd(q[1]);
    check(call(212,p[1],&m,0)==1);
    check(send(r.fd,"A",1,0)==1 && receive(q[0],out,1,0)==1 && out[0]=='A');
    return 0;
}

static int signal_mask(void){
    int ep=call(20,0,0,0);
    struct event e;
    word action[]={(word)handler,0,0,0};
    word blocked=1UL<<9,empty=0,was=0;
    check(!four(134,10,action,0,8) && !four(135,0,&blocked,0,8));
    check(!call(129,call(172,0,0,0),10,0) && !caught);
    check(six(22,ep,&e,1,500,&empty,8)==-4 && caught==10);
    check(!four(135,0,0,&was,8) && (was&blocked));
    return 0;
}

// Exercise glibc's actual wrappers and fork callbacks in addition to the
// raw Linux ABI. The loader and libc come from the same Debian tree.
extern int socketpair(int,int,int,int *);
extern int eventfd(unsigned,int);
extern int epoll_create1(int);
extern int epoll_ctl(int,int,int,struct event *);
extern int epoll_wait(int,struct event *,int,int);
extern int fork(void);
extern int waitpid(int,int *,int);
extern long read(int,void *,word);
extern long write(int,const void *,word);
extern int close(int);
static int libc_ipc(void){
    int p[2],status=-1;
    int ep=epoll_create1(CE),fd=eventfd(0,0);
    struct event e={1,42};
    check(ep>=0 && fd>=0 && socketpair(1,1,0,p)==0 && !epoll_ctl(ep,1,fd,&e));
    int child=fork();
    word n=9;
    if(!child){
        check(!close(p[1]) && write(p[0],"OK",2)==2 && write(fd,&n,8)==8);
        return 0;
    }
    check(child>0 && !close(p[0]) && epoll_wait(ep,&e,1,500)==1 && e.data==42);
    check(read(fd,&n,8)==8 && n==9 && read(p[1],out,2)==2 && out[1]=='K');
    check(waitpid(child,&status,0)==child && status==0);
    return 0;
}

struct multi { struct msg header; unsigned length; };
_Static_assert(sizeof(struct multi)==64,"AArch64 mmsghdr");
#define transmit(fd,m,n,f) four(269,fd,m,n,f)
#define collect(fd,m,n,f,t) six(243,fd,m,n,f,t,0)
static int packets(void){
    int p[2];
    pair(2,p);
    struct vector v[]={{"AB",2},{0,0},{"xyz",3}};
    struct multi batch[3]={0};
    for(int i=0;i<3;i++) {
        batch[i].header.vec=v+i;
        batch[i].header.n=1;
        batch[i].length=99;
    }
    check(transmit(p[0],batch,3,0)==3);
    check(batch[0].length==2 && batch[1].length==0 && batch[2].length==3);
    for(int i=0;i<3;i++){
        batch[i].length=99;
        v[i]=(struct vector){out+i*4,2};
    }
    check(collect(p[1],batch,3,0x20,0)==3);
    check(batch[0].length==2 && batch[1].length==0 && batch[2].length==3);
    check(out[1]=='B' && out[8]=='x' && out[9]=='y' && (batch[2].header.flags&32));
    check(collect(p[1],batch,1,0x40,0)==-11);
    check(collect(p[1],batch,0,0,0)==0 && transmit(p[0],batch,0,0)==0);
    return 0;
}
static int batch_wait(int first){
    int p[2]; pair(5,p);
    struct vector v[]={{out,1},{out+1,1}};
    struct multi m[2]={0};
    m[0].header.vec=v; m[1].header.vec=v+1;
    m[0].header.n=m[1].header.n=1;
    struct duration d={2,0};
    if(!first)check(send(p[0],"a",1,0)==1);
    long child=call(220,17,0,0);
    if(!child){
        check(later()==0 && send(p[0],"b",1,0)==1);
        return 0;
    }
    check(collect(p[1],m,2,first?0x10000:0,&d)==(first?1:2));
    check(d.sec>=0 && d.sec<2 && d.sub>=0 && d.sub<1000000000);
    check(m[0].length==1 && m[1].length==!first);
    check(first?out[0]=='b':(out[0]=='a' && out[1]=='b'));
    check(reap(child));
    return 0;
}
static int batch_errors(void){
    int p[2]; pair(2,p);
    struct vector v={"T",1};
    struct multi m[2]={0};
    m[0].header.vec=&v; m[1].header.vec=(void*)-1;
    m[0].header.n=m[1].header.n=1;
    check(transmit(p[0],m,2,0)==1 && m[0].length==1 && !m[1].length);
    v.at=out;
    check(collect(p[1],m,2,0,0)==1 && out[0]=='T');
    check(transmit(p[0],m+1,1,0)==-14);
    struct pollfd event={p[1],0,0};
    struct duration zero={0,0};
    check(six(73,&event,1,&zero,0,8,0)==1 && (event.ready&8));
    int err=0,len=4;
    check(get(p[1],4,&err,&len)==0);
    check(err==14 && get(p[1],4,&err,&len)==0 && err==0);
    check(receive(p[1],out,1,64)==-11);
    struct duration d={0,1000000000};
    check(collect(p[1],m,1,64,&d)==-22);
    check(send(p[0],"1",1,0)==1 && send(p[0],"2",1,0)==1);
    d.sub=0; m[1]=m[0];
    check(collect(p[1],m,2,0,&d)==1 && out[0]=='1');
    check(receive(p[1],out,1,64)==1 && out[0]=='2');
    return 0;
}

static int reset_pending(void){
    long listener=create(1),client=create(1);
    check(!call(200,listener,name,sizeof(name)) && !call(201,listener,1,0));
    check(!call(203,client,name,sizeof(name)));
    closefd(listener);
    check(receive(client,out,1,64)==-104);
    check(receive(client,out,1,64)==0);
    return 0;
}

static int socket_buffers(void){
    static const int kinds[]={1,2,5};
    for(int i=0;i<3;i++){
        int p[2],kind=kinds[i];
        pair(kind,p);
        for(int key=7;key<=8;key++){
            int got=-1,len=4,request=1<<20;
            check(!get(p[0],key,&got,&len) && got==212992 && len==4);
            check(!set(p[0],key,&request,4));
            check(!get(p[0],key,&got,&len) && got==2*request);
            request=1;
            check(!set(p[0],key,&request,4));
            check(!get(p[0],key,&got,&len) && got==(key==7?4608:2304));
            check(!get(p[1],key,&got,&len) && got==212992);
        }
        if(kind!=1){
            check(send(p[0],data,4577,64)==-90);
            check(send(p[0],data,4576,64)==4576);
            check(receive(p[1],out,sizeof out,64)==4576);
        }
        closefd(p[0]);
        closefd(p[1]);
    }
    return 0;
}

int main(int argc,char **argv){
    if(argc!=2)return 125;
    const char *arg=argv[1];
    switch(arg[0]){
        case 'a':return basics();
        case 'b':return server(1);
        case 'c':return server(5);
        case 'd':return backlog();
        case 'e':return datagram();
        case 'f':return packet(2);
        case 'g':return packet(5);
        case 'h':return rights();
        case 'i':return credentials();
        case 'j':return flow();
        case 'k':return timed();
        case 'l':return counters();
        case 'm':return multiplex();
        case 'n':return lifetime();
        case 'o':return pressure();
        case 'p':return poll_wait();
        case 'q':return interrupt(0);
        case 'r':return interrupt(1);
        case 'A':return interrupt(2);
        case 'B':return reset_pending();
        case 'C':return socket_buffers();
        case 'D':return registry();
        case 'E':return pathname(0);
        case 'F':return pathname(1);
        case 's':return errors();
        case 't':return pass_socket();
        case 'u':return signal_mask();
        case 'v':return libc_ipc();
        case 'w':return packets();
        case 'x':return batch_wait(0);
        case 'y':return batch_wait(1);
        case 'z':return batch_errors();
        default:return 127;
    }
}
