// SPDX-License-Identifier: GPL-3.0-or-later
#include "arm_probe.h"

#define block 8192
#define length (20*block+77)
#define open(name,flags) four(56,-100,name,flags,0755)
#define read(fd,p,n) call(63,fd,p,n)
#define write(fd,p,n) call(64,fd,p,n)
#define pread(fd,p,n,off) four(67,fd,p,n,off)
#define pwrite(fd,p,n,off) four(68,fd,p,n,off)
#define seek(fd,p,whence) call(62,fd,p,whence)
#define truncate(fd,p) call(46,fd,p,0)
#define fresh (64|128|2)
static unsigned char data[length];

static unsigned char pattern(int i) {
    return (i*37+i/block*13+1)%251;
}
static int valid(int start,int n) {
    for(int i=0;i<n;i++)if(data[i]!=pattern(start+i))return 0;
    return 1;
}
static int seed(void) {
    long f=open("f",fresh);
    for(int i=0;i<length;i++)data[i]=pattern(i);
    struct vector v[]={{data,3},{data+3,block+5},{0,0},{data+block+8,length-block-8}};
    check(f>=0 && call(66,f,v,4)==length && seek(f,0,1)==length);
    check(!six(37,-100,"f",-100,"alias",0,0));
    return 0;
}
static int metadata(void) {
    long f=open("alias",0);
    check(f>=0 && seek(f,0,2)==length && !read(f,data,4));
    check(!pread(f,data,0,0) && !pread(f,data,8,length+1));
    return 0;
}
static int vector(void) {
    long f=open("f",0);
    struct vector v[]={{data,block-3},{data+block-3,5},{data+block+2,length-block-2}};
    check(f>=0 && call(65,f,v,3)==length && valid(0,length));
    check(seek(f,0,1)==length && pread(f,data,1,0)==1 && valid(0,1));
    check(seek(f,0,1)==length);
    return 0;
}
static int hits(void) {
    long f=open("f",0),a=open("alias",0);
    check(f>=0 && a>=0 && pread(f,data,12,block-6)==12 && valid(block-6,12));
    check(pread(a,data,9,block-4)==9 && valid(block-4,9));
    check(pread(f,data,512,length-7)==7 && valid(length-7,7));
    return 0;
}
static int send_file(void) {
    long f=open("f",0);
    int pipe[2],pair[2];
    long pos=block+5;
    check(f>=0 && !call(59,pipe,0,0) && four(71,-1,f,0,1)==-9);
    check(four(71,pipe[1],f,&pos,61)==61 && pos==block+66);
    check(read(pipe[0],data,61)==61 && valid(block+5,61) && !seek(f,0,1));
    check(!four(199,1,1,0,pair));
    check(four(71,pair[0],f,0,55)==55 && read(pair[1],data,55)==55 && valid(0,55));
    check(seek(f,0,1)==55);
    return 0;
}
static int concurrent(void) {
    long f=open("f",0),warm=open("alias",0);
    check(f>=0 && warm>=0);
    closefd(warm);
    long child=call(220,17,0,0);
    if(!child) {
        check(!later());
        long other=open("alias",0);
        check(other>=0 && pread(other,data,19,2*block)==19 && valid(2*block,19));
        return 0;
    }
    check(child>0 && read(f,data,59)==59 && valid(0,59));
    check(reap(child) && valid(0,59));
    return 0;
}
static int patch(void) {
    long f=open("f",2),a=open("alias",2);
    check(f>=0 && a>=0 && pwrite(f,"12345678",8,block-4)==8 && !seek(f,0,1));
    check(pread(a,data,10,block-5)==10);
    check(data[0]==pattern(block-5) && data[9]==pattern(block+4));
    for(int i=0;i<8;i++)check(data[i+1]=='1'+i);
    check(pwrite(a,"x",1,block)==1 && pread(f,data,1,block)==1 && data[0]=='x');
    check(!truncate(f,block+1) && !truncate(a,length));
    check(pread(a,data,block,block)==block && data[0]=='x');
    for(int i=1;i<block;i++)check(!data[i]);
    check(pread(f,data,block,block*2)==block);
    for(int i=0;i<block;i++)check(!data[i]);
    return 0;
}
static int verify(void) {
    long f=open("f",0);
    check(f>=0 && read(f,data,length)==length && valid(0,block-4));
    for(int i=0;i<4;i++)check(data[block-4+i]=='1'+i);
    check(data[block]=='x');
    for(int i=block+1;i<length;i++)check(!data[i]);
    return 0;
}
static int quota(void) {
    long f=open("f",fresh|0x1000);
    check(f>=0 && write(f,data,block*2)==block && seek(f,0,2)==block);
    check(write(f,data,1)==-28 && pread(f,data,1,block-1)==1);
    return 0;
}
static int sparse(void) {
    long f=open("large",fresh);
    check(f>=0 && pwrite(f,"abc",3,length)==3 && seek(f,0,2)==length+3);
    check(!truncate(f,length+block*2) && pread(f,data,8,length-2)==8);
    check(!data[0] && !data[1] && data[2]=='a' && data[4]=='c' && !data[7]);
    check(!truncate(f,1) && !truncate(f,length+3));
    check(pread(f,data,3,length)==3 && !data[0] && !data[1] && !data[2]);
    return 0;
}
static int install(void) {
    long src=open("/bin/true",0),dst=open("true",fresh);
    long n=read(src,data,sizeof data);
    check(n>block && n<=16*block && write(dst,data,n)==n);
    return 0;
}
static int launch(void) {
    const char *args[]={"true",0};
    call(221,"true",args,0);
    return 249;
}
static int bad_image(void) {
    const char *args[]={"bad",0};
    check(call(221,"bad",args,0)==-8);
    check(open("bad",0)>=0);
    return 0;
}
// Make both the actual Debian PIE and its PT_INTERP cold writable files.
// The original /lib path is longer, so no ELF offsets need to move.
static word field(const unsigned char *p,int bytes) {
    word value=0;
    for(int i=0;i<bytes;i++)value|=(word)p[i]<<(8*i);
    return value;
}
static long interp_offset(long n) {
    if(n<64 || field(data+54,2)!=56)return -1;
    word off=field(data+32,8),count=field(data+56,2);
    if(off>(word)n || count>((word)n-off)/56)return -1;
    for(word i=0;i<count;i++,off+=56)
        if(field(data+off,4)==3)return off;
    return -1;
}
static const char loader[]="/tmp/ld";
static int copy_elf(const char *src,const char *dst,int patch_interp) {
    long in=open(src,0),out=open(dst,fresh);
    check(in>=0 && out>=0);
    for(long pos=0;;) {
        long n=read(in,data,20*block);
        check(n>=0);
        if(!n)break;
        if(!pos && patch_interp) {
            long ph=interp_offset(n);
            check(ph>=0);
            word at=field(data+ph+8,8);
            check(at<=(word)n-sizeof loader && field(data+ph+32,8)>=sizeof loader);
            for(unsigned j=0;j<sizeof loader;j++)data[at+j]=loader[j];
        }
        check(write(out,data,n)==n);
        pos+=n;
    }
    closefd(in);
    closefd(out);
    return 0;
}
static int prepare(void) {
    check(!copy_elf("/bin/bash","bash",1));
    check(!copy_elf("/lib/ld-linux-aarch64.so.1","ld",0));
    // Unmapped tail larger than both the cache and the actual program.
    check(!six(37,-100,"bash",-100,"other",0,0));
    long f=open("bash",2);
    check(f>=0 && !truncate(f,6*1024*1024));
    return 0;
}
static int libraries(void) {
    check(!copy_elf("/lib/aarch64-linux-gnu/libc.so.6","libc.so.6",0));
    check(!copy_elf("/lib/aarch64-linux-gnu/libtinfo.so.6","libtinfo.so.6",0));
    return 0;
}
static int shell(int child,int writable) {
    const char *args[]={"bash","--norc","--noprofile","-c",
                        "test \"$LABEL:$1\" = 'continued:two words'","bash","two words",0};
    const char *env[]={"LABEL=continued","LC_ALL=C","PATH=/bin",
        writable?"LD_LIBRARY_PATH=/tmp":0,0};
    volatile unsigned char *old=0;
    if(writable) {
        long f=open("bash",0);
        old=(void *)six(222,0,4096,3,2,f,0);
        check((long)old>0 && old[0]==127);
        old[0]=3;
        closefd(f);
    }
    long pid=child?call(220,0x4111,0,0):0;
    if(!pid) {
        call(221,"bash",args,env);
        call(94,249,0,0);
        return 249;
    }
    check(reap(pid) && (!old || old[0]==3));
    return 0;
}
static int relocate(void) {
    long f=open("bash",2);
    check(f>=0 && read(f,data,block)==block);
    long ph=interp_offset(block);
    check(ph>=0);
    // Move only the interpreter name across two non-PT_LOAD cache blocks.
    word off=4*1024*1024-3;
    check(pwrite(f,loader,sizeof loader,off)==(long)sizeof loader);
    check(pwrite(f,&off,sizeof off,ph+8)==(long)sizeof off);
    return 0;
}
static int pair(void) {
    long a=call(220,17,0,0);
    if(!a)return shell(0,0);
    long b=call(220,17,0,0);
    if(!b)return launch();
    check(reap(a) && reap(b));
    return 0;
}
static int changed(void) {
    long alias=open("other",2);
    long warm=open("bash",0);
    check(alias>=0 && warm>=0);
    closefd(warm);
    long child=call(220,17,0,0);
    if(!child) {
        // The first block is in flight. A same-size write through a
        // hardlink must invalidate the pending load before its next read.
        check(!later() && !seek(alias,0,1));
        check(pwrite(alias,"\177",1,0)==1);
        return 0;
    }
    const char *args[]={"bash","-c","exit 17",0};
    check(child>0 && call(221,"bash",args,0)==-26);
    check(reap(child));
    return 0;
}
static int rollback(void) {
    long fd=open("/bin/true",CE);
    const char *args[]={"bash",0};
    data[0]=117;
    check(fd>=0 && call(221,"bash",args,0)==-8);
    check(read(fd,640u<<20,1)==-14);
    check(data[0]==117 && read(fd,data,1)==1 && data[0]==127);
    return 0;
}
#define map(a,n,p,flags,fd,pos) six(222,a,n,p,flags,fd,pos)
static int mapping(void) {
    long f=open("f",0),a=open("alias",2);
    check(f>=0 && a>=0);
    volatile unsigned char *p=(void *)map(0,length+block,3,2,f,0);
    check((long)p>0 && !seek(f,0,1));
    volatile unsigned char *q=(void *)map(0,block,1,1,f,4096);
    check((long)q>0 && call(226,q,block,3)==-13);
    check(map(0,block,3,1,f,0)==-13);
    closefd(f);
    check(open("/bin/true",0)==f);
    // The first access to this page is a kernel copy to a pipe.
    int pipe[2];
    check(!call(59,pipe,0,0) && write(pipe[1],p+4092,12)==12);
    check(read(pipe[0],data,12)==12 && valid(4092,12));
    check(p[length-1]==pattern(length-1) && !p[length]);
    check(q[0]==pattern(4096));
    p[length-1]=253; // Truncating a full private page revokes the COW copy too.
    p[4096]=253;
    check(q[0]==pattern(4096) && pwrite(a,"x",1,4096)==1);
    check(q[0]=='x' && p[4096]==253);
    long child=call(220,17,0,0);
    if(!child) {
        check(p[4096]==253 && q[0]=='x');
        p[4096]=254;
        check(pwrite(a,"y",1,4096)==1 && q[0]=='y' && p[4096]==254);
        check(!truncate(a,block));
        return 0;
    }
    check(reap(child) && p[4096]==253 && q[0]=='y');
    check(!call(233,p+4096,4096,4) && p[4096]=='y');
    child=call(220,17,0,0);
    if(!child) { (void)p[length-1]; return 99; }
    int status=-1;
    check(child>0 && call(260,child,&status,0)==child && (status&~128)==7);
    check(!truncate(a,length+block) && !p[length-1] && !p[length+4096]);
    check(pwrite(a,"abc",3,block-1)==3 && p[block-1]=='a' && q[4096]=='b');
    check(!truncate(a,block+1) && !q[4097]);
    // A kernel write into a private mapping must promote it too.
    check(pread(f,p+4096,1,0)==1 && p[4096]==127 && q[0]=='y');
    check(!call(226,p+4096,4096,1) && !call(226,p+4096,4096,3));
    check(!call(233,p+4096,4096,4) && p[4096]=='y');
    check(!call(35,-100,"f",0) && !call(35,-100,"alias",0));
    closefd(a);
    long other=open("other",fresh);
    check(other>=0 && write(other,"z",1)==1);
    check(!call(233,p,block,4) && p[0]==pattern(0) && p[4096]=='y');
    check(map(p,4096,3,0x12,other,0)==(long)p && p[0]=='z' && p[4096]=='y');
    check(!call(215,p,length+block,0) && !call(215,q,block,0));
    return 0;
}

// The first block is pinned before the second read parks the mapper.
// A competing hardlink write must update that already staged frame.
static int racing(void) {
    long f=open("f",0),a=open("alias",2);
    check(f>=0 && a>=0 && pread(f,data,1,0)==1 && valid(0,1));
    long child=call(220,17,0,0);
    if(!child) {
        check(!later() && !seek(a,0,1) && pwrite(a,"z",1,0)==1);
        return 0;
    }
    volatile unsigned char *p=(void *)map(0,3*block,1,2,f,0);
    check((long)p>0 && reap(child));
    check(p[0]=='z' && p[1]==pattern(1) && p[2*block]==pattern(2*block));
    return 0;
}
// Exercise the Guest's bounded file frame pool without a large disk.
// Two ranges per process fit on opposite sides of the interpreter.
// With 108 MiB reserved a failed 27 MiB replacement must preserve
// the child's data and release the prefix it already acquired.
static int pressure(void) {
    const long span=27L<<20;
    long f=open("small",fresh),g=open("second",fresh);
    check(f>=0 && g>=0 && write(f,"a",1)==1 && write(g,"c",1)==1);
    volatile unsigned char *p=(void *)map(0,span,3,2,f,0);
    long q=map(0,span,3,2,f,span);
    check((long)p>0 && q>0 && p[0]=='a');
    p[0]='b';
    long child=call(220,17,0,0);
    if(!child) {
        check(p[0]=='b');
        check(map(p,span,3,0x12,g,0)==(long)p && p[0]=='c');
        check(map(q,span,3,0x12,g,span)==q);
        p[0]='d';
        check(map(p,span,3,0x12,g,2*span)==-12 && p[0]=='d');
        check(map(p,span,3,0x12,f,0)==(long)p && p[0]=='a');
        check(map(p,span,3,0x12,f,2*span)==(long)p);
        return 0;
    }
    check(reap(child) && p[0]=='b');
    check(map(p,span,3,0x12,g,0)==(long)p && p[0]=='c');
    check(!call(215,p,span,0) && !call(215,q,span,0));
    return 0;
}
int main(int argc,char **argv) {
    if(argc!=2 || call(49,"tmp",0,0))return 254;
    switch(argv[1][0]){
        case 'a':return seed();
        case 'b':return metadata();
        case 'c':return vector();
        case 'd':return hits();
        case 'e':return send_file();
        case 'f':return concurrent();
        case 'g':return patch();
        case 'h':return verify();
        case 'i':return quota();
        case 'j':return sparse();
        case 'k':return install();
        case 'l':return launch();
        case 'm':{
            long f=open("bad",fresh);
            check(f>=0 && write(f,"bad",3)==3);
            return 0;
        }
        case 'n':return bad_image();
        case 'o':return prepare();
        case 'p':return shell(0,0);
        case 'q':return shell(1,0);
        case 'r':{
            long f=open("ld",2);
            check(f>=0 && pwrite(f,"x",1,0)==1);
            return 0;
        }
        case 's':return rollback();
        case 't':return relocate();
        case 'u':return shell(0,0);
        case 'v':return pair();
        case 'w':return changed();
        case 'x':return libraries();
        case 'y':return shell(0,1);
        case 'z':return shell(1,1);
        case 'A':return mapping();
        case 'B':return pressure();
        case 'C':return racing();
        default:return 253;
    }
}
