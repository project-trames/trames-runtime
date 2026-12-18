// SPDX-License-Identifier: GPL-3.0-or-later
#include "arm_probe.h"
#define create(t) call(198,16,t,0)
#define bind(fd,a) call(200,fd,a,12)
#define get(fd,k) six(209,fd,1,k,&value,&len,0)
#define send(fd,q) six(206,fd,&q,q.h.size,0,&kernel,12)
#define recv(fd,f) four(207,fd,buf,sizeof buf,f)
struct address { unsigned family,port,groups; };
struct header { unsigned size; unsigned short type,flags; unsigned seq,port; };
struct request { struct header h; unsigned body[6]; };
struct msg { void *name; word size; struct vector *vec; word n; void *control; word capacity; unsigned flags; };
struct replies {struct msg m;unsigned length;};
static const struct address kernel={16,0,0};
static unsigned buf[16384];
static struct request dump(unsigned short type,unsigned seq){
    return (struct request){{17,type,0x301,seq,0},{0}};
}
static int ports(void) {
    long a=create(3|CE|NB),b=create(2),c=create(3);
    int value=-1,len=4;
    check(a>=0 && b>=0 && c>=0 && call(25,a,1,0)==1 && (call(25,a,3,0)&NB));
    check(!get(a,3) && value==3 && !get(b,3) && value==2);
    check(!get(a,38) && !value && !get(a,39) && value==16);
    check(recv(a,0)==-11 && call(200,a,&kernel,11)==-22);
    struct address first={0},second={0};
    len=12;
    check(!call(204,a,&first,&len) && len==12 && first.family==16 && !first.port);
    check(!bind(a,&kernel) && !call(204,a,&first,&len) && first.port && !first.groups);
    check(bind(b,&first)==-98 && !bind(b,&kernel));
    check(!call(204,b,&second,&len) && second.port && second.port!=first.port);
    long copy=call(23,a,0,0);
    check(copy>=0);
    closefd(a);
    check(bind(c,&first)==-98);
    closefd(copy);
    check(!bind(c,&first) && !call(203,c,&kernel,12));
    check(!call(205,c,&second,&len) && second.family==16 && !second.port && !second.groups);
    return 0;
}
static int dumps(void){
    long fd=create(3|NB);
    int len=12;
    struct address addr;
    check(fd>=0 && !bind(fd,&kernel) && !call(204,fd,&addr,&len));
    for(unsigned type=18;type<=26;type+=4){
        struct request q=dump(type,type+100);
        check(send(fd,q)==17);
        unsigned seen=0,done=0;
        while(!done){
            struct address from={0,9,9};
            struct vector v[2]={{buf,7},{(char*)buf+7,sizeof buf-7}};
            struct msg m={&from,12,v,2,0,0,0};
            long n=call(212,fd,&m,0);
            check(n>=16 && !m.flags && !m.capacity && m.size==12);
            check(from.family==16 && !from.port && !from.groups);
            for(unsigned offset=0;offset<(unsigned)n;){
                struct header *h=(void*)((char*)buf+offset);
                check(h->size>=16 && h->size<=(unsigned)n-offset && h->seq==q.h.seq);
                check(h->port==addr.port && (h->flags&2));
                if(h->type==3){
                    check(h->size>=20 && !*(int*)(h+1));
                    done=1;
                }else{
                    check(h->type==type-2);
                    unsigned *data=(void*)(h+1);
                    if(type==18 && data[1]==1 && data[2]&8)seen|=1;
                    if(type==22 && data[1]==1){
                        if((data[0]&65535)==0x802)seen|=1;
                        if((data[0]&65535)==0x800a)seen|=2;
                    }
                    if(type==26 && (data[0]&255)==2)seen|=1;
                }
                offset+=(h->size+3)&~3u;
            }
        }
        check(seen==(type==22?3u:1u) && recv(fd,0)==-11);
    }
    return 0;
}
static int direct(void){
    long fd=create(2|NB);
    struct request q={{32,18,5,81,0},{0,1}};
    struct vector v[]={{&q,13},{(char*)&q+13,19}};
    struct msg m={0,0,v,2,0,0,0};
    check(fd>=0 && call(211,fd,&m,0)==32);
    check(recv(fd,0)>=32 && (buf[1]&65535)==16 && buf[2]==81 && buf[5]==1);
    check(recv(fd,0)>=36 && (buf[1]&65535)==2 && !buf[4] && buf[7]==81);
    q.body[1]=0x7fffffff;
    check(call(64,fd,&q,32)==32 && recv(fd,0)>=36 && (buf[1]&65535)==2 && (int)buf[4]==-19);
    q=(struct request){{36,26,1,84,0},{0x2002,0,0,0x10008,0x0100007f}};
    check(send(fd,q)==36 && recv(fd,0)>=28 && (buf[1]&65535)==24 && buf[2]==84);
    check((buf[4]&65535)==0x2002 && buf[5]>>24==2);
    return 0;
}
static int peek(void){
    long fd=create(3|NB),ep=call(20,0,0,0);
    struct event ev={1,77};
    check(fd>=0 && ep>=0 && !ctl(ep,1,fd,&ev) && !wait(ep,&ev,1,0));
    struct request q=dump(18,93);
    check(send(fd,q)==17 && wait(ep,&ev,1,0)==1 && ev.data==77);
    long n=four(207,fd,buf,8,34);
    check(n>16 && (buf[1]&65535)==16);
    struct vector v={buf,9};
    struct msg m={0,0,&v,1,0,0,0};
    check(call(212,fd,&m,0)==9 && (m.flags&32));
    check(recv(fd,0)>=20 && (buf[1]&65535)==3 && !wait(ep,&ev,1,0));
    return 0;
}
static int wake(void){
    long fd=create(3);
    struct duration tv={2,0};
    check(fd>=0 && !six(208,fd,1,20,&tv,16,0));
    long child=call(220,17,0,0);
    if(!child){
        struct request q=dump(22,41);
        return later() || send(fd,q)!=17;
    }
    check(child>0 && call(63,fd,buf,sizeof buf)>=24 && (buf[1]&65535)==20 && buf[2]==41);
    check(reap(child));
    return 0;
}
static int batch(void){
    long fd=create(2|NB);
    struct request q=dump(22,57);
    struct vector v={&q,17};
    struct replies out={.m={0,0,&v,1,0,0,0}};
    check(fd>=0 && four(269,fd,&out,1,0)==1 && out.length==17);
    struct vector a={buf,sizeof buf/2},b={buf+8192,sizeof buf/2};
    struct replies in[2]={{.m={0,0,&a,1,0,0,0}},{.m={0,0,&b,1,0,0,0}}};
    check(four(243,fd,in,2,0)==2 && in[0].length>=24 && in[1].length>=20);
    // A multipart response can span more datagrams than the first vector.
    // Validate every record and the completion, including a split v4/v6 dump.
    unsigned seen=0,done=0;
    for(int i=0;!done;i++){
        unsigned char *at=i==1?(void *)(buf+8192):(void *)buf;
        long n=i<2?(long)in[i].length:recv(fd,0);
        check(n>=16);
        while(n){
            struct header *h=(void *)at;
            check(!done && n>=16 && h->size>=16 && h->size<=n && h->seq==57 && (h->flags&2));
            if(h->type==3){
                check(h->size>=20 && !*(int*)(h+1));
                done=1;
            }else{
                check(h->type==20 && h->size>=24);
                unsigned *data=(void *)(h+1);
                if(data[1]==1 && (data[0]&255)==2)seen|=1;
                if(data[1]==1 && (data[0]&255)==10)seen|=2;
            }
            unsigned step=(h->size+3)&~3u;
            check(step<=n);
            at+=step;n-=step;
        }
    }
    check(seen==3 && recv(fd,0)==-11);
    return 0;
}
static int ancillary(void){
    long fd=create(3|NB);
    int one=1;
    check(fd>=0 && !six(208,fd,1,16,&one,4,0) && !six(208,fd,1,29,&one,4,0));
    struct request q=dump(18,65);
    check(send(fd,q)==17);
    struct vector v={buf,sizeof buf};
    struct { word length; unsigned level,type,pid,uid,gid,zero; word pad[6]; } c={0};
    struct msg m={0,0,&v,1,&c,sizeof c,0};
    check(call(212,fd,&m,2)>=32 && m.capacity==32 && !m.flags);
    check(c.length==28 && c.level==1 && c.type==2 && !c.pid && !c.uid && !c.gid);
    m.capacity=8;
    check(call(212,fd,&m,0)>=32 && (m.flags&8));
    return 0;
}
int main(int argc,char **argv){
    check(argc==2);
    switch(argv[1][0]){
        case 'a':return ancillary();
        case 'p':return ports();
        case 'e':return peek();
        case 'd':return dumps();
        case 'q':return direct();
        case 'w':return wake();
        case 'b':return batch();
    }
    return 1;
}
