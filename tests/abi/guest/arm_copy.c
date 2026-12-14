// SPDX-License-Identifier: GPL-3.0-or-later
#include "arm_probe.h"
#define open(p,f) four(56,-100,p,f,0644)
#define fresh 0xc2
#define write(f,p,n) call(64,f,p,n)
#define pread(f,p,n,o) four(67,f,p,n,o)
#define seek(f,n) call(62,f,n,0)
#define pos(f) call(62,f,0,1)
#define copy(i,x,o,y,n) six(285,i,x,o,y,n,0)
#define send(o,i,x,n) four(71,o,i,x,n)
#define mount(p,opt) six(40,"tmpfs",p,"tmpfs",0,opt,0)
#define block 8192
#define size (3*block+67)
static unsigned char buf[size];

static unsigned char pattern(long i){return (i*37+i/257+7)%251;}
static int verify(long fd,long at,long start,long n){
    check(pread(fd,buf,n,at)==n);
    for(long i=0;i<n;i++)check(buf[i]==pattern(start+i));
    return 0;
}
static int seed(long fd,long n){
    for(int i=0;i<size;i++)buf[i]=pattern(i);
    check(fd>=0 && write(fd,buf,n)==n && !seek(fd,0));
    return 0;
}
static int offsets(long in,long out){
    long x=13,y=9;
    check(copy(in,&x,out,&y,size)==size-13 && x==size && y==size-4);
    check(!pos(in) && !pos(out) && !verify(out,9,13,size-13));
    check(!copy(in,&x,out,0,1) && !pos(out));
    check(copy(in,0,out,&y,11)==11 && pos(in)==11 && y==size+7);
    check(!pos(out) && !verify(out,size-4,0,11));
    long alias=call(23,in,0,0);
    check(alias>=0 && copy(alias,0,out,0,17)==17 && pos(in)==28 && pos(out)==17);
    check(!verify(out,0,11,17));
    check(copy(in,&x,out,0,0)==0 && pos(out)==17);
    return 0;
}
static int errors(long in,long out){
    long dir=open(".",0),path=open("src",0x200000),append=open("dst",0x401),w=open("src",1);
    int p[2];
    check(dir>=0 && path>=0 && append>=0 && w>=0 && !call(59,p,0,0));
    check(copy(-1,1,out,1,1)==-9 && copy(in,1,-1,0,1)==-9);
    check(copy(dir,0,out,0,1)==-21 && copy(in,0,dir,0,1)==-21);
    check(copy(path,1,out,1,1)==-9 && copy(in,0,path,0,1)==-9);
    check(copy(in,0,p[1],0,1)==-22 && copy(p[0],0,out,0,1)==-22);
    check(copy(w,0,out,0,1)==-9 && copy(in,0,append,0,1)==-9);
    check(send(append,in,0,1)==-22 && send(out,w,0,1)==-9);
    check(six(285,in,0,out,0,3,1)==-22 && copy(in,1,out,0,3)==-14);
    check(copy(in,0,out,1,3)==-14 && copy(dir,1,out,0,1)==-14);
    long x=-1,y=-2,z=0x7fffffffffffffffL;
    check(copy(in,&x,out,0,1)==-75 && copy(in,0,out,&x,1)==-75);
    check(copy(in,&y,out,0,1)==-22 && copy(in,0,out,&y,1)==-22);
    check(copy(in,0,out,&z,1)==-27 && !pos(in) && !pos(out));
    check(six(285,in,0,out,0,3,1UL<<32)==3 && pos(in)==3 && pos(out)==3);
    return 0;
}
static int aliases(long in){
    check(!six(37,-100,"src",-100,"alias",0,0));
    long out=open("alias",2),x=0,y=block;
    check(out>=0 && copy(in,&x,out,&y,block+1)==-22 && !x && y==block);
    check(copy(in,0,in,0,10)==-22 && !pos(in));
    check(copy(in,&x,out,&y,block)==block && x==block && y==block*2);
    check(!verify(in,block,0,block));
    x=size-5;y=0;
    check(copy(in,&x,out,&y,100)==5 && y==5 && !verify(in,0,size-5,5));
    return 0;
}
static int readonly(long in,long out){
    long *p=(void *)six(222,0,4096,1,0x22,-1,0);
    long x=3,y=0;
    check((long)p>0 && copy(in,p,out,&y,0)==0);
    check(copy(in,p,out,&y,3)==-14 && y==3 && !verify(out,0,0,3));
    check(copy(in,&x,out,p,5)==-14 && x==8 && !verify(out,0,3,5));
    check(copy(in,0,out,p,7)==-14 && pos(in)==7 && !pos(out));
    check(copy(in,p,out,0,8)==-14 && pos(out)==8 && !verify(out,0,0,8));
    return 0;
}
static int mapped(long in,long out){
    check(!call(46,out,size,0));
    volatile unsigned char *m=(void *)six(222,0,size,1,1,out,0);
    check((long)m>0);
    check(!m[block]);
    check(copy(in,0,out,0,size)==size && m[block]==pattern(block) && m[size-1]==pattern(size-1));
    check(!call(215,m,size,0));
    return 0;
}
static int sending(long in,long out){
    long x=7;
    check(send(out,in,&x,size)==size-7 && x==size && !pos(in));
    check(pos(out)==size-7 && !verify(out,0,7,size-7));
    check(!send(out,in,&x,4) && send(out,in,0,4)==4 && pos(in)==4);
    check(!verify(out,size-7,0,4));
    return 0;
}
static int events(long in,long out){
    long watch=call(26,NB,0,0),a=call(27,watch,"src",1),b=call(27,watch,"dst",2);
    check(watch>=0 && a>=0 && b>=0 && copy(in,0,out,0,size)==size);
    unsigned r[12];
    check(call(63,watch,r,sizeof(r))==32);
    check((r[0]==a && r[1]==1 && r[4]==b && r[5]==2) ||
          (r[0]==b && r[1]==2 && r[4]==a && r[5]==1));
    check(!copy(in,0,out,0,1) && call(63,watch,r,sizeof(r))==-11);
    return 0;
}
static char stack[16384] __attribute__((aligned(16)));
static long old_in,old_out,replacement;
static volatile int replaced;
extern long peer(word flags, void *top);
asm(".global peer\npeer:\n mov x8,#220\n svc 0\n cbz x0,replace_pair\n ret\n");
__attribute__((used,noreturn)) static void replace_pair(void){
    if(later() || call(24,replacement,old_in,0)!=old_in || call(24,replacement,old_out,0)!=old_out)
        call(94,224,0,0);
    replaced=1;
    call(93,0,0,0);
    __builtin_unreachable();
}
static int reuse(long in,long out){
    long keep=call(23,out,0,0);
    old_in=in;old_out=out;replacement=open("offsets",0);
    long *p=(void *)six(222,0,block*2,3,2,replacement,0);
    check(keep>=0 && replacement>=0 && (long)p>0);
    check(peer(0x10f00,stack+sizeof(stack))>0);
    check(copy(in,p,out,p+1024,size)==size-13);
    check(replaced && p[0]==size && p[1024]==size-4);
    check(!verify(keep,9,13,size-13) && !pos(replacement));
    check(copy(in,0,out,0,1)==-9);
    return 0;
}
static int cold(long in,long out){
    long offsets=open("offsets",0);
    long *p=(void *)six(222,0,block*2,3,2,offsets,0);
    check(offsets>=0 && (long)p>0);
    long pid=call(220,17,0,0);
    if(!pid){
        check(!later());
        return 0;
    }
    check(pid>0 && copy(in,p,out,p+1024,size)==size-13);
    check(p[0]==size && p[1024]==size-4 && !pos(in) && !pos(out));
    check(reap(pid) && !verify(out,9,13,size-13));
    return 0;
}
int main(int argc,char **argv){
    check(argc>=2);
    char k=argv[1][0];
    if(argc==3){
        if(argv[2][0]=='r')check(!mount("/tmp",k=='q'?"size=32k":"size=4m"));
        check(!call(49,"tmp",0,0));
        if(k=='t'){
            char *args[]={"/bin/dash","-c","printf 'file\\n' >/tmp/a && /bin/cat /tmp/a >/tmp/b && read x </tmp/b && test \"$x\" = file",0};
            call(221,args[0],args,0);
            return 251;
        }
    }
    int existing=k=='c'||k=='f'||k=='h'||k=='l'||k=='u';
    long in=open("src",existing?2:fresh);
    check(in>=0 && (existing || !seed(in,k=='q'?3*block:size)));
    if(k=='p'){
        long fd=open("offsets",fresh),x=13,y=9;
        check(fd>=0 && write(fd,&x,8)==8 && four(68,fd,&y,8,block)==8 && !call(81,0,0,0));
        return 0;
    }
    if(k=='h'){
        long fd=open("dst",0);
        check(fd>=0 && !verify(fd,9,13,size-13));
        return 0;
    }
    long out=open("dst",fresh|((k=='c'||k=='q'||k=='l')?0x1000:0));
    check(out>=0);
    switch(k){
        case 'o':return offsets(in,out);
        case 'e':
            if(argc==3){
                // EL1's relocated zero segment is not a user buffer.
                check(copy(in,0x1b0000,out,0,1)==-14);
                check(pread(in,0x1b0000,1,0)==-14);
            }
            return errors(in,out);
        case 'a':return aliases(in);
        case 'r':return readonly(in,out);
        case 'm':
            if(argc==3 && argv[2][0]=='d'){
                long ro=six(222,0,4096,1,1,out,0);
                check(ro>0 && call(226,ro,4096,3)==-13 && !call(215,ro,4096,0));
                check(six(222,0,4096,3,1,out,0)==-19);
            }
            return mapped(in,out);
        case 's':return sending(in,out);
        case 'i':return events(in,out);
        case 'c':return cold(in,out);
        case 'u':return reuse(in,out);
        case 'l':{
            for(int i=0;i<block;i++)buf[i]=pattern(i);
            check(four(68,in,buf,block,0)==block);
            long x=0,y=0;
            check(copy(in,&x,out,&y,size)==block && x==block && y==block);
            check(!verify(out,0,0,block) && copy(in,&x,out,&y,1)==-5);
            check(x==block && y==block);
            return 0;
        }
        case 'f':check(copy(in,0,out,0,42)==-5 && !pos(in) && !pos(out));return 0;
        case 'b':{
            long pid=call(220,17,0,0);
            if(!pid){check(copy(in,0,out,0,291)==291);return 0;}
            check(reap(pid) && pos(in)==291 && pos(out)==291 && !verify(out,0,0,291));
            return 0;
        }
        case 'q':{
            long x=0,y=0;
            check(copy(in,&x,out,&y,size)==block && x==block && y==block);
            check(copy(in,&x,out,&y,1)==-28 && x==block && y==block);
            check(!verify(out,0,0,block));
            return 0;
        }
        case 'x':{
            check(!mount("/run","size=512k"));
            long fd=open("/run/cross",fresh);
            check(fd>=0 && copy(in,0,fd,0,63)==-18 && !pos(in) && !pos(fd));
            check(send(fd,in,0,63)==63 && !verify(fd,0,0,63));
            return 0;
        }
    }
    return 250;
}
