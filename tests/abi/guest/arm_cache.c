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
// Run the same provider recovery and cold user-copy matrix in both windows.
#ifdef HIGH_MAPPINGS
static word hint=1UL<<40;
static long high_map(word a,word n,word p,word flags,long fd,word pos){
    if(!a){a=hint;hint+=(n+4095)&~4095UL;}
    long result=six(222,a,n,p,flags,fd,pos);
    if(result>=0 && (word)result!=a)call(94,209,0,0);
    return result;
}
#define map(a,n,p,flags,fd,pos) high_map((word)(a),n,p,flags,fd,pos)
#else
#define map(a,n,p,flags,fd,pos) six(222,a,n,p,flags,fd,pos)
#endif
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
    check((long)p>0 && p[block]==pattern(block) && p[2*block]==pattern(2*block) && reap(child));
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
#define mib (1UL<<20)
static int big_file(void) {
    long f=open("big",fresh);
    check(f>=0 && !truncate(f,4*mib));
    check(pwrite(f,"A",1,0)==1 && pwrite(f,"B",1,mib+4096)==1);
    check(pwrite(f,"C",1,2*mib)==1 && pwrite(f,"DE",2,3*mib)==2);
    check(pwrite(f,"F",1,4*mib-1)==1);
    // add x0,x0,#1 / ret. The cold instruction fetch must preserve x0.
    const unsigned code[]={0x91000400,0xd65f03c0};
    check(pwrite(f,code,sizeof code,3*mib+block)==sizeof code);
    check(pwrite(f,"big",4,100)==4);
    return 0;
}
static int few_pages(void) {
    long f=open("big",0);
    check(f>=0);
    volatile unsigned char *p=(void *)map(0,4*mib,3,2,f,0);
    check((long)p>0);
    closefd(f);
    long source=open("/bin/true",0);
    check(source==f);
    int pipe[2];
    check(!call(59,pipe,0,0));
    // Kernel reads and writes fault distinct cold blocks before EL0.
    check(write(pipe[1],p+2*mib,1)==1 && read(pipe[0],data,1)==1 && data[0]=='C');
    check(read(source,p+3*mib,1)==1 && p[3*mib]==127 && p[3*mib+1]=='E');
    check(!call(233,p+3*mib,4096,4) && p[3*mib]=='D');
    check(p[0]=='A' && p[mib+4096]=='B' && p[4*mib-1]=='F');
    check(!call(215,p,4*mib,0));
    return 0;
}
static int vector_pages(void) {
    long f=open("big",0),src=open("/bin/true",0);
    check(f>=0 && src>=0);
    unsigned char *p=(void *)map(0,4*mib,3,2,f,0);
    check((long)p>0);
    int pipe[2];
    check(!call(59,pipe,0,0) && write(pipe[1],"uv",2)==2);
    // A one-byte suffix, despite the large final destination.
    struct vector v[]={{p,1},{p+2*mib,mib}};
    check(call(65,pipe[0],v,2)==2 && p[0]=='u' && p[2*mib]=='v');
    check(seek(src,-1,2)>0 && read(src,p+mib,mib)==1);
    check(!read(src,p+3*mib,mib));
    long dst=open("copy",fresh);
    struct vector source[]={{p+3*mib,2},{p+4*mib-1,1}};
    check(dst>=0 && call(66,dst,source,2)==3 && seek(dst,0,1)==3);
    check(pread(dst,data,3,0)==3 && data[0]=='D' && data[1]=='E' && data[2]=='F');
    return 0;
}
static int executable(void) {
    long f=open("big",0);
    check(f>=0);
    long pc=map(0,4096,5,2,f,3*mib+block);
    check(pc>0);
    closefd(f);
    word value=0x1020304050607080UL;
    check(((word (*)(word))pc)(value)==value+1);
    return 0;
}
static int names(void) {
    long f=open("big",0);
    check(f>=0);
    volatile unsigned char *p=(void *)map(0,4*mib,3,2,f,0);
    check((long)p>0);
    closefd(f);
    // openat's directory fd is x0. The first argument must survive a
    // cold path copy without repeating an open or changing the fd table.
    check(open(p+100,0)==f);
    check(!call(35,-100,"big",0));
    closefd(f);
    check(open("replacement",fresh)==f && write(f,"!",1)==1);
    check(p[mib+4096]=='B' && p[4*mib-1]=='F');
    return 0;
}
static int populate_pages(void) {
    long f=open("big",0);
    // Only the last mapping should fetch blocks. MAP_NORESERVE and
    // MAP_POPULATE | MAP_NONBLOCK leave disjoint file ranges cold.
    check(f>=0 && map(0,3*block,1,0x4002,f,8*block)>0);
    check(map(0,3*block,1,0x18002,f,16*block)>0);
    check(map(0,3*block,1,0x8002,f,0)>0);
    return 0;
}
static int together(void) {
    long f=open("big",0);
    volatile unsigned char *p=(void *)map(0,4*mib,1,2,f,0);
    check(f>=0 && (long)p>0);
    long child=call(220,17,0,0);
    if(!child) {
        check(!later() && !seek(f,0,1) && p[mib+4096]=='B');
        return 0;
    }
    check(child>0 && p[mib+4096]=='B' && reap(child));
    return 0;
}
static int failure(void) {
    long f=open("big",0),src=open("/bin/true",0);
    volatile unsigned char *p=(void *)map(0,4*mib,3,2,f,0);
    check(f>=0 && src>=0 && (long)p>0);
    check(read(src,p,1)==-14 && !seek(src,0,1));
    check(open(p+100,0)==-14);
    long child=call(220,17,0,0);
    if(!child) { (void)p[0];return 99; }
    int status=-1;
    check(child>0 && call(260,child,&status,0)==child && (status&~128)==7);
    return 0;
}
static int untouched(void) {
    long f=open("big",0);
    volatile unsigned char *p=(void *)map(0,4*mib,0,2,f,0);
    check(f>=0 && (long)p>0);
    long child=call(220,17,0,0);
    if(!child) { (void)p[0];return 99; }
    int status=-1;
    check(child>0 && call(260,child,&status,0)==child && (status&~128)==11);
    check(!call(226,p,4*mib,3) && !call(215,p,4*mib,0));
    return 0;
}
// A peer replaces the mapping while its old inode read is in flight.
// A late completion cannot reinstall the old frame into this address.
static char peer_stack[16384] __attribute__((aligned(16)));
static volatile unsigned char *shared;
static long descriptor;
static struct vector *volatile active_vector;
static int sender,donor_fd,reader;
static int event_fd;
static volatile word operand;
extern long spawn(word flags, void *top);
asm(".global spawn\nspawn:\n mov x8,#220\n svc 0\n cbz x0,remapper\n ret\n");
__attribute__((used,noreturn)) static void remapper(void) {
    if(event_fd){
        word value=1;
        if(later())call(94,214,0,0);
        if(shared){
            // Replace the poll output while the waiter is asleep.
            if(map(shared,4096,3,0x12,descriptor,0)!=(long)shared ||
               write(event_fd,&value,8)!=8)call(94,215,0,0);
        }else if(descriptor){
            if(call(24,descriptor,event_fd,0)!=event_fd ||
               seek(descriptor,0,1))call(94,216,0,0);
        }else{
            operand=42;
            if(read(event_fd,&value,8)!=8 || value!=~1UL)call(94,217,0,0);
        }
        call(93,0,0,0);
        __builtin_unreachable();
    }
    if(reader){
        // A synchronous seek after the competing read also records that
        // the original storage request is still outstanding.
        if(later() || read(reader,data,1)!=1 || data[0]!='x' ||
           seek(descriptor,0,1))call(94,213,0,0);
        call(93,0,0,0);
        __builtin_unreachable();
    }
    if(active_vector){
        if(later() || call(24,descriptor,donor_fd,0)!=donor_fd ||
           call(24,descriptor,sender,0)!=sender)call(94,212,0,0);
        active_vector->at="!";
        call(93,0,0,0);
        __builtin_unreachable();
    }
    if(later() || seek(descriptor,0,1) ||
       map(shared,4096,3,0x32,-1,0)!=(long)shared)call(94,211,0,0);
    shared[0]='r';
    call(93,0,0,0);
    __builtin_unreachable();
}
static int remap_pending(void) {
    descriptor=open("big",0);
    shared=(void *)map(0,4096,1,2,descriptor,0);
    check(descriptor>=0 && (long)shared>0);
    check(spawn(0x10f00,peer_stack+sizeof peer_stack)>0);
    check(shared[0]=='r' && pread(descriptor,data,1,0)==1 && data[0]=='A');
    return 0;
}
struct msghdr {
    void *name; word size; struct vector *vec; word count;
    void *control; word capacity; unsigned flags;
};
struct mmsg { struct msghdr h; unsigned len; };
struct rights { word len; int level,type,fd; };
_Static_assert(sizeof(struct mmsg)==64,"LP64 mmsghdr");
#define sockpair(kind) check(!four(199,1,(kind)|NB,0,pair))
#define cold_socket(kind) int pair[2]; long f=open("big",0); \
    unsigned char *p=(void *)map(0,4*mib,3,2,f,0); \
    check(f>=0 && (long)p>0); sockpair(kind)
static int socket_short(void) {
    cold_socket(1);
    check(write(pair[0],"x",1)==1 && four(207,pair[1],p,4*mib,0)==1 && *p=='x');
    check(read(pair[1],p+mib,3*mib)==-11);
    return 0;
}
static int socket_vectors(void) {
    cold_socket(5);
    struct vector tx[]={{p,1},{p+mib+4096,1}};
    struct vector peek={p+2*mib,1};
    struct msghdr h={.vec=&peek,.count=1,.control=p+2*block,.capacity=65536};
    struct vector rx[]={{p+3*mib,mib},{p+4*block,mib}};
    check(call(66,pair[0],tx,2)==2);
    check(call(212,pair[1],&h,0x22)==2 && p[2*mib]=='A' && (h.flags&32) && !h.capacity);
    check(call(65,pair[1],rx,2)==2 && p[3*mib]=='A' && p[3*mib+1]=='B');
    check(call(65,pair[1],rx,2)==-11);
    return 0;
}
static int socket_rights(int fail) {
    cold_socket(2);
    long donor=open("/bin/true",0);
    struct rights rights={20,1,1,donor},*out=(void *)(p+2*mib-16);
    struct vector tx={fail?(void *)"A":p,1},rx={fail?data:p+mib,mib};
    struct msghdr a={.vec=&tx,.count=1,.control=&rights,.capacity=24};
    struct msghdr b={.vec=&rx,.count=1,.control=out,.capacity=65536};
    check(donor>=0 && call(211,pair[0],&a,0)==1);
    closefd(donor);
    if(fail){
        check(call(212,pair[1],&b,0)==-14 && !data[0] && b.capacity==65536);
        b.control=out=&rights;
        b.capacity=24;
    }
    check(call(212,pair[1],&b,0x40000000)==1 && b.capacity==24);
    check(*(unsigned char *)rx.at=='A' && out->len==20 && out->fd==donor);
    check(call(25,donor,1,0)==1 && read(donor,data,1)==1 && data[0]==127);
    check(read(pair[1],data,1)==-11);
    return 0;
}
static int socket_lengths(void) {
    cold_socket(2);
    // Both first msg_len fields are on cold pages, after the transfer.
    // The second send is a zero datagram with an all-zero header.
    struct mmsg *a=(void *)(p+block-56),*b=(void *)(p+mib+block-56);
    struct vector tx={p+2*mib,1}, rx={p+3*mib,mib};
    a[0].h=(struct msghdr){.vec=&tx,.count=1};
    b[0].h=(struct msghdr){.vec=&rx,.count=1};
    check(four(269,pair[0],a,2,0)==2 && a[0].len==1 && !a[1].len);
    check(six(243,pair[1],b,2,0,0,0)==2 && b[0].len==1 && !b[1].len);
    check(p[3*mib]=='C' && read(pair[1],data,1)==-11);
    return 0;
}
static int socket_prefix(void) {
    cold_socket(2);
    struct vector tx={"x",1},rx={data,1},bad={p,1};
    struct mmsg a[2]={{{.vec=&tx,.count=1},7},{{.vec=&bad,.count=1},7}};
    struct mmsg b[2]={{{.vec=&rx,.count=1},7},{{.vec=&bad,.count=1},7}};
    check(four(269,pair[0],a,2,0)==1 && a[0].len==1 && a[1].len==7);
    check(write(pair[0],"y",1)==1);
    check(six(243,pair[1],b,2,0,0,0)==1 && b[0].len==1 && b[1].len==7);
    int err=0,len=4;
    check(!six(209,pair[1],1,4,&err,&len,0) && err==14);
    check(data[0]=='x' && read(pair[1],data,1)==1 && data[0]=='y');
    check(read(pair[1],data,1)==-11);
    return 0;
}
static int socket_rejected(void) {
    cold_socket(2);
    check(four(206,pair[0],p,4*mib,0)==-90);
    struct vector too_big={p,4*mib};
    struct mmsg a[2]={{{.vec=&too_big,.count=1},7},{{.vec=(void *)(p+block),.count=1},7}};
    check(four(269,pair[0],a,2,0)==-90 && a[0].len==7);
    check(call(212,pair[1],&a[0],0)==-11);
    check(write(pair[0],"x",1)==1);
    unsigned len=110;
    check(six(207,pair[1],data,1,0,p,&len)==1 && !len && data[0]=='x');
    return 0;
}
static int socket_metadata(void) {
    cold_socket(2);
    // Zeroed file ranges form an empty iovec and an empty msghdr.
    struct msghdr h={.vec=(void *)(p+block),.count=1};
    check(call(211,pair[0],&h,0)==0);
    check(call(212,pair[1],p+2*block,0)==0);
    check(read(pair[1],data,1)==-11);
    return 0;
}
static int socket_race(void) {
    cold_socket(2);
    descriptor=f;
    sender=pair[0];
    donor_fd=open("/bin/true",0);
    struct rights rights={20,1,1,donor_fd};
    struct vector tx={p,1},rx={data,1};
    struct msghdr h={.vec=&tx,.count=1,.control=&rights,.capacity=24};
    active_vector=&tx;
    check(donor_fd>=0 && spawn(0x10f00,peer_stack+sizeof peer_stack)>0);
    check(call(211,sender,&h,0)==1 && tx.at!=p);
    check(read(sender,data,1)==1 && *data=='A');
    h.vec=&rx;
    check(call(212,pair[1],&h,0)==1 && data[0]=='A');
    check(rights.fd!=donor_fd && read(rights.fd,data,1)==1 && *data==127);
    return 0;
}
static int socket_partial(void) {
    cold_socket(1);
    // Request a one-block send window independently of the default.
    int requested=block/2;
    check(!six(208,pair[0],1,7,&requested,sizeof requested,0));
    check(!call(25,pair[0],4,0) && !call(25,pair[1],4,0));
    struct vector tx[]={{data,block},{p,1}};
    struct mmsg a={.h={.vec=tx,.count=2}};
    data[0]='T';
    long child=call(220,17,0,0);
    if(!child){
        check(read(pair[1],data,block)==block && data[0]=='T');
        return 0;
    }
    check(child>0 && four(269,pair[0],&a,1,0)==1 && a.len==block);
    check(reap(child) && four(207,pair[1],data,1,64)==-11);
    return 0;
}
static int socket_room(void) {
    cold_socket(1);
    // Request a one-block send window independently of the default.
    int requested=block/2;
    check(!six(208,pair[0],1,7,&requested,sizeof requested,0));
    check(four(206,pair[0],p,4*mib,0)==block);
    check(write(pair[0],p+mib,mib)==-11);
    check(read(pair[1],data,block)==block && data[0]=='A');
    return 0;
}
static int socket_address(void) {
    const char src[]={1,0,0,'s'},dst[]={1,0,0,'d'};
    long f=open("big",0),a=call(198,1,2|NB,0),b=call(198,1,2|NB,0);
    unsigned char *p=(void *)map(0,4*mib,3,2,f,0),*name=p+2*block-4;
    check(f>=0 && a>=0 && b>=0 && (long)p>0);
    check(!call(200,a,src,4) && !call(200,b,dst,4));
    check(six(206,a,p+2*mib,1,0,dst,4)==1);
    // The first four file bytes hold 65. Copy only the actual 4-byte name.
    check(six(207,b,data,1,0,name,p)==1 && *(unsigned *)p==4);
    check(data[0]=='C' && name[0]==1 && name[3]=='s');
    return 0;
}
static int socket_compete(void) {
    cold_socket(2);
    descriptor=f;
    reader=pair[1];
    check(write(pair[0],"x",1)==1 && write(pair[0],"y",1)==1);
    check(spawn(0x10f00,peer_stack+sizeof peer_stack)>0);
    check(read(reader,p,1)==1 && *p=='y' && data[0]=='x');
    check(read(reader,data,1)==-11);
    return 0;
}
#define cold_device() long f=open("big",0); \
    unsigned char *p=(void *)map(0,4*mib,3,2,f,0); \
    check(f>=0 && (long)p>0)
static int event_short(void) {
    cold_device();
    long fd=call(19,37,NB,0);
    check(fd>=0 && read(fd,p,4*mib)==8 && *(word *)p==37);
    check(read(fd,p+mib,3*mib)==-11);
    return 0;
}
static int event_empty(void) {
    cold_device();
    word mask=1UL<<9;
    long fd=call(19,0,NB,0),t=call(85,1,NB,0),s=four(74,-1,&mask,8,NB);
    long ep=call(20,0,0,0);
    struct event ev={1,73};
    check(fd>=0 && t>=0 && s>=0 && ep>=0 && !ctl(ep,1,fd,&ev));
    check(read(fd,p,mib)==-11 && read(t,p+mib,mib)==-11 && read(s,p+2*mib,mib)==-11);
    check(read(s,p,127)==-22 && read(t,p,7)==-22 && write(fd,p,7)==-22);
    check(!wait(ep,p+3*mib,64,0) && !ctl(ep,2,fd,p));
    return 0;
}
static int event_vectors(void) {
    cold_device();
    long fd=call(19,0,NB,0),t=call(85,1,NB,0);
    struct vector out[]={{p+mib,8},{p+block,mib}};
    check(fd>=0 && t>=0 && write(fd,p,8)==8);
    check(call(65,fd,out,2)==8 && *(word *)(p+mib)==65);
    check(!call(29,t,0x40085400,p+2*mib) && read(t,p+3*mib,mib)==8);
    check(*(word *)(p+3*mib)==67 && read(t,p+block,8)==-11);
    // An int input ends at a block boundary. FIONBIO must not read past it.
    check(!call(29,fd,0x5421,p+3*block-4) && !(call(25,fd,3,0)&NB));
    return 0;
}
static int event_signals(void) {
    cold_device();
    word set=1UL<<39,other=set|(1UL<<9);
    long pid=call(172,0,0,0),fd=four(74,-1,&set,8,NB);
    int raw[32]={40,0,-1,0,(int)pid,(int)call(174,0,0,0),17};
    unsigned char *dst=p+block-128;
    check(fd>=0 && !four(135,0,&other,0,8) && !call(129,pid,10,0));
    check(!call(138,pid,40,raw));
    raw[6]++;
    check(!call(138,pid,40,raw));
    check(read(fd,dst,mib)==256 && *(int *)(dst+44)==17 && *(int *)(dst+128+44)==18);
    check(read(fd,p+2*mib,mib)==-11 && four(74,fd,&other,8,NB)==fd);
    check(read(fd,p+3*mib,mib)==128 && *(unsigned *)(p+3*mib)==10);
    return 0;
}
static int event_edges(void) {
    cold_device();
    long a=call(19,1,NB,0),b=call(19,1,NB,0),ep=call(20,0,0,0);
    struct event ev={0xc0000001,22},*out=(void *)(p+block-16);
    check(a>=0 && b>=0 && ep>=0 && !ctl(ep,1,a,&ev));
    ev.data=23;
    check(!ctl(ep,1,b,&ev) && wait(ep,out,64,0)==2);
    check(out[0].data+out[1].data==45 && out[0].mask==1 && out[1].mask==1);
    check(!wait(ep,p+mib,64,0));
    ev.data=24;
    struct duration zero={0};
    check(!ctl(ep,3,a,&ev) && six(441,ep,p+3*block-16,64,&zero,0,8)==1);
    check(((struct event *)(p+3*block-16))->data==24 && !wait(ep,p+mib,64,0));
    return 0;
}
static int event_failure(void) {
    cold_device();
    word mask=1UL<<9,temporary=1UL<<11,value=7,after=0;
    long fd=call(19,5,NB,0),t=call(85,1,NB,0),ep=call(20,0,0,0),s=four(74,-1,&mask,8,NB);
    check(fd>=0 && t>=0 && ep>=0 && s>=0 && !four(135,0,&mask,0,8));
    check(!call(29,t,0x40085400,&value));
    struct event ev={0xc0000001,11},out[2];
    check(!ctl(ep,1,fd,&ev));
    ev.data=12;
    check(!ctl(ep,1,t,&ev));
    // The first record is writable, the second needs a failing read.
    check(map(p+4096,4096,3,0x32,-1,0)==(long)(p+4096));
    check(six(22,ep,p+block-16,2,0,&temporary,8)==-14);
    check(!*(word *)(p+block-8));
    check(!four(135,0,0,&after,8) && (after&(mask|temporary))==mask);
    check(wait(ep,out,2,0)==2 && out[0].data+out[1].data==23);
    check(read(fd,p,8)==-14 && read(fd,&value,8)==8 && value==5);
    check(read(t,p,8)==-14 && read(t,&value,8)==8 && value==7);
    check(!call(129,call(172,0,0,0),10,0));
    check(read(s,p,128)==-14 && read(s,data,128)==128 && data[0]==10);
    check(write(fd,p,8)==-14 && read(fd,&value,8)==-11);
    return 0;
}
static int event_terminal(void) {
    cold_device();
    struct vector in[]={{p,1},{p+mib,mib},{p+3*mib,mib}};
    check(call(65,0,in,3)==3 && p[0]=='o' && p[mib]=='k' && p[mib+1]=='\n');
    check(!read(0,p+3*mib,mib));
    check(!call(29,0,0x5413,p+4*block-8));
    struct vector out[]={{p+2*mib,mib},{p+3*mib,mib}};
    check(call(66,1,out,2)==2046);
    return 0;
}
static int event_remap(int select) {
    descriptor=open("big",0);
    event_fd=call(19,0,NB,0);
    shared=(void *)map(0,4096,3,0x22,-1,0);
    check(descriptor>=0 && event_fd>0 && (long)shared>0);
    volatile struct pollfd *poll=(void *)shared;
    volatile word *set=(void *)shared;
    struct duration timeout={2,0};
    if(select)*set=1UL<<event_fd;
    else *poll=(struct pollfd){event_fd,1,0};
    check(spawn(0x10f00,peer_stack+sizeof peer_stack)>0);
    if(select){
        check(six(72,event_fd+1,set,0,0,&timeout,0)==1);
        check(*set==(1UL<<event_fd));
    }else{
        check(six(73,poll,1,&timeout,0,8,0)==1);
        check(poll->fd==65 && poll->ready==1);
    }
    return 0;
}
static int event_operand(void) {
    event_fd=call(19,0,0,0);
    word full=~1UL,value=0;
    operand=9;
    check(event_fd>0 && write(event_fd,&full,8)==8);
    check(spawn(0x10f00,peer_stack+sizeof peer_stack)>0);
    check(write(event_fd,&operand,8)==8 && operand==42);
    check(read(event_fd,&value,8)==8 && value==9);
    return 0;
}
static int event_replace(void) {
    cold_device();
    descriptor=f;
    event_fd=call(19,17,NB,0);
    check(event_fd>0 && spawn(0x10f00,peer_stack+sizeof peer_stack)>0);
    check(read(event_fd,p,8)==8 && *(word *)p==17);
    check(read(event_fd,data,1)==1 && data[0]=='A');
    return 0;
}
static int event_streams(void) {
    cold_device();
    struct vector in[]={{p,1},{p+mib,mib},{p+3*mib,mib}};
    check(call(65,0,in,3)==3 && p[0]=='o' && p[mib]=='k' && p[mib+1]=='\n');
    check(!read(0,p+3*mib,mib));
    struct vector out[]={{p+2*mib,mib},{p+3*mib,mib}};
    check(call(66,1,out,2)==4092 && !write(2,p+3*mib,mib));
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
        case 'D':return big_file();
        case 'E':return few_pages();
        case 'F':return vector_pages();
        case 'G':return executable();
        case 'H':return names();
        case 'I':return populate_pages();
        case 'J':return together();
        case 'K':return failure();
        case 'L':return untouched();
        case 'M':return remap_pending();
        case 'N':return socket_short();
        case 'O':return socket_vectors();
        case 'P':return socket_rights(0);
        case 'Q':return socket_lengths();
        case 'R':return socket_rights(1);
        case 'S':return socket_prefix();
        case 'T':return socket_rejected();
        case 'U':return socket_metadata();
        case 'V':return socket_race();
        case 'W':return socket_partial();
        case 'X':return socket_room();
        case 'Y':return socket_address();
        case 'Z':return socket_compete();
        case '0':return event_short();
        case '1':return event_empty();
        case '2':return event_vectors();
        case '3':return event_signals();
        case '4':return event_edges();
        case '5':return event_failure();
        case '6':return event_terminal();
        case '7':return event_remap(0);
        case '8':return event_operand();
        case '9':return event_replace();
        case '+':return event_remap(1);
        case '-':return event_streams();
        default:return 253;
    }
}
