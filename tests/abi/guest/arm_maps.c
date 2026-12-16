// SPDX-License-Identifier: GPL-3.0-or-later
#include "arm_probe.h"
extern int sscanf(const char *,const char *,...);
extern int snprintf(char *,word,const char *,...);
extern char *strstr(const char *,const char *);
extern int strcmp(const char *,const char *);
extern word pthread_self(void);
extern int pthread_getattr_np(word,void *);
extern int pthread_attr_getstack(void *,void **,word *);
extern int pthread_attr_destroy(void *);
#define MAPS "/proc/self/maps"
#define open(p) call(56,-100,p,0)
#define fork() six(220,17,0,0,0,0,0)
#define map(n,p,f,fd,o) six(222,0,n,p,f,fd,o)
static char text[131072];
static int snapshot(long fd,word chunk){
    if(fd<0||call(62,fd,0,0))return 0;
    long n,used=0;
    while((n=call(63,fd,text+used,chunk))>0){
        used+=n;
        if(used+chunk>=sizeof text)return 0;
    }
    text[used]=0;
    return !n && used>0 && text[used-1]=='\n';
}
struct vma {word start,end,offset,major,minor,ino;char mode[5];};
static int find(word addr,struct vma *out,const char *label){
    word prev=0;
    int found=0;
    for(char *s=text;*s;){
        struct vma v;
        char *end=strstr(s,"\n");
        if(!end)return -1;
        if(sscanf(s,"%lx-%lx %4s %lx %lx:%lx %lu",&v.start,&v.end,v.mode,&v.offset,
                  &v.major,&v.minor,&v.ino)!=7 || v.start<prev || v.end<=v.start)return -1;
        if(v.start<=addr && addr<v.end){
            char *name=strstr(s,label);
            if(!name || name>=end)return -1;
            *out=v;
            found++;
        }
        prev=v.end;
        s=end+1;
    }
    return found;
}
static int attributes(void){
    word attr[16],len;
    void *base;
    check(!pthread_getattr_np(pthread_self(),attr));
    check(!pthread_attr_getstack(attr,&base,&len));
    check((word)base<=(word)&attr && (word)&attr<(word)base+len);
    check(!pthread_attr_destroy(attr));
    long fd=open(MAPS);
    check(snapshot(fd,17));
    struct vma v;
    check(find((word)&attr,&v,"[stack]")==1 && !strcmp(v.mode,"rw-p") && !v.ino);
    check(find((word)attributes,&v,"probe")==1 && v.ino && !strcmp(v.mode,"r-xp"));
    check(strstr(text,"ld-linux-aarch64.so.1") && strstr(text,"libc.so.6"));
    char first[7];
    check(four(67,fd,first,7,0)==7);
    for(int i=0;i<7;i++)check(first[i]==text[i]);
    closefd(fd);
    return 0;
}
static int edits(word size){
    struct vma v;
    long fd=open(MAPS);
    long p=map(size,0,0x22,-1,0);
    check(p>0 && snapshot(fd,4096));
    check(find(p,&v,"")==1 && !strcmp(v.mode,"---p") && v.end>=p+size);
    check(!call(226,p+4096,8192,2));
    check(snapshot(fd,113) && find(p+4096,&v,"")==1);
    check(v.start==(word)p+4096 && v.end==(word)p+12288 && !strcmp(v.mode,"-w-p"));
    *(volatile char *)(p+4096)=13;
    check(!call(226,p+4096,8192,3) && !call(233,p+4096,4096,4));
    check(snapshot(fd,1024) && find(p+4096,&v,"")==1 && !strcmp(v.mode,"rw-p"));
    check(!call(215,p+8192,4096,0) && snapshot(fd,512));
    check(!find(p+8192,&v,"") && find(p+4096,&v,"")==1 && v.end==(word)p+8192);
    check(!call(215,p,size,0) && snapshot(fd,4096) && !find(p,&v,""));
    closefd(fd);
    return 0;
}
static int files(int kind){
    if(kind==2)check(!six(40,"tmpfs","/tmp","tmpfs",0,0,0));
    long fd=kind?four(56,-100,"tmp/mapped",66,0600):call(279,"a\nb",0,0);
    check(fd>=0 && !call(46,fd,24576,0));
    word st[16];
    check(!call(80,fd,st,0));
    long p=map(12288,3,2,fd,4096),q=map(4096,kind==1?1:3,1,fd,0);
    check(p>0 && q>0);
    closefd(fd);
    if(kind){
        check(!four(38,-100,"tmp/mapped",-100,"tmp/final"));
        check(!call(35,-100,"tmp/final",0));
    }
    const char *label=kind?"/tmp/final (deleted)":"/memfd:a\\012b (deleted)";
    long m=open(MAPS);
    struct vma v;
    check(snapshot(m,4096) && find(p,&v,label)==1);
    check(v.ino==st[1] && v.offset==4096 && !strcmp(v.mode,"rw-p"));
    check((v.major<<8|(v.minor&255)|((v.minor&~255UL)<<12))==st[0]);
    check(find(q,&v,label)==1 && !strcmp(v.mode,kind==1?"r--s":"rw-s") && v.offset==0);
    *(volatile char *)p=7;
    check(!call(226,p+4096,4096,1));
    check(snapshot(m,4096) && find(p+4096,&v,label)==1 && v.offset==8192 && !strcmp(v.mode,"r--p"));
    check(find(p+8192,&v,label)==1 && v.offset==12288);
    long child=fork();
    if(!child){
        long own=open(MAPS);
        *(volatile char *)p=11;
        check(snapshot(own,4096) && find(p,&v,label)==1 && v.ino==st[1] && v.offset==4096);
        return 0;
    }
    check(reap(child) && *(volatile char *)p==7);
    check(!call(215,p,12288,0) && !call(215,q,4096,0));
    check(snapshot(m,4096) && !strstr(text,label));
    closefd(m);
    return 0;
}
static int lifetime(void){
    int gate[2],ready[2],info[32];
    check(!call(59,gate,0,0) && !call(59,ready,0,0));
    long inherited=open(MAPS);
    long child=fork();
    if(!child){
        long p=map(4096,3,0x22,-1,0);
        struct vma v;
        check(p>0 && snapshot(inherited,1024) && !find(p,&v,""));
        check(call(64,ready[1],&p,8)==8 && call(63,gate[0],text,1)==1);
        return 0;
    }
    long p;
    closefd(ready[1]);
    check(child>0 && call(63,ready[0],&p,8)==8);
    char name[48];
    snprintf(name,sizeof name,"/proc/%ld/maps",child);
    long fd=open(name);
    struct vma v;
    check(snapshot(fd,1024) && find(p,&v,"")==1);
    check(call(64,gate[1],"x",1)==1 && !six(95,1,child,info,4|0x1000000,0,0));
    long zombie=open(name);
    check(zombie>=0 && call(63,zombie,text,8)==0);
    // The old mm can disappear while its PID and proc row are still
    // waitable. The descriptor must stay at EOF even after slot reuse.
    check(!call(62,fd,0,0) && !call(63,fd,text,8));
    long reuse=fork();
    if(!reuse){check(call(63,gate[0],text,1)==1);return 0;}
    check(reuse>0 && !call(62,fd,0,0) && !call(63,fd,text,8));
    check(call(64,gate[1],"x",1)==1 && reap(reuse));
    check(reap(child));
    long replacement=fork();
    if(!replacement){check(!later());return 0;}
    check(!call(62,fd,0,0));
    long result=call(63,fd,text,8);
    check(reap(replacement));
    check(result==-3);
    return 0;
}
static int mount_maps(void){
    check(!six(40,"proc","/tmp","proc",0,0,0));
    long fd=open("/tmp/1/maps");
    check(snapshot(fd,240) && strstr(text,"/usr/bin/probe"));
    check(!call(39,"/tmp",2,0) && snapshot(fd,240));
    closefd(fd);
    return 0;
}
#define HIGH (5UL<<30)
#define P 4096
#define fixed(a,n,p,f,d,o) six(222,a,n,p,(f)|16,d,o)
#define byte(a) (*(volatile unsigned char *)(a))
// Populate more than one sparse grant segment in one address space.
// Split distant inherited leaves, then reclaim and fault them back as zero.
static int pooled(void){
    const word size=512UL<<20;
    long p=map(size,3,0x22,-1,0);
    check(p>0);
    for(word i=0;i<size;i+=P)byte(p+i)=1+i/P%251;
    long child=fork();
    if(!child){
        for(word i=0;i<size;i+=2UL<<20){
            check(byte(p+i)==1+i/P%251);
            byte(p+i)=0;
        }
        byte(p+size-P)=0;
        return 0;
    }
    check(reap(child));
    for(word i=0;i<size;i+=P)check(byte(p+i)==1+i/P%251);
    check(!call(233,p,size,4));
    for(word i=0;i<size;i+=2UL<<20)check(!byte(p+i));
    check(!byte(p+size-P) && !call(215,p,size,0));
    return 0;
}
static int wide_archive(void){
    long f=open("/proc/self/exe"),m=open(MAPS);
    const word size=512UL<<20;
    long p=map(size,1,2,f,0);
    check(f>=0 && p>0 && (word)p>=1UL<<32 && byte(p)==127);
    struct vma v;
    check(snapshot(m,117) && find(p,&v,"/")==1 && v.ino && v.end-v.start==size);
    check(!call(226,p,P,3));
    long alias=map(P,1,2,f,0);
    check(alias>0 && byte(alias)==127);
    byte(p)=55;
    check(byte(alias)==127 && !call(233,p,P,4) && byte(p)==127);
    check(!call(226,p,P,0) && !call(215,p,P,0));
    check(fixed(p,P,3,0x22,-1,0)==p && !byte(p));
    check(fixed(p+P,P,3,0x22,-1,0)==p+P);
    byte(p+P)=76;
    check(six(222,p+P,P,1,0x100002,f,0)==-17 && byte(p+P)==76);
    check(fixed(p+P,P,1,2,f,0)==p+P && byte(p+P)==127);
    check(snapshot(m,109) && find(p+2*P,&v,"/")==1 && v.offset==2*P);
    closefd(f);
    int status=-1;
    long child=fork();
    if(!child){(void)byte(p+size-P);return 201;}
    check(child>0 && call(260,child,&status,0)==child && (status&127)==7);
    check(!call(215,p,size,0) && !call(215,alias,P,0));
    closefd(m);
    return 0;
}
static int mixed(void){
    long f=call(279,"mixed",2,0),m=open(MAPS);
    check(f>=0 && !call(46,f,8*P,0));
    check(six(222,HIGH,8*P,3,0x100022,-1,0)==HIGH);
    check(fixed(HIGH+P,3*P,3,1,f,0)==HIGH+P);
    check(fixed(HIGH+4*P,3*P,3,2,f,0)==HIGH+4*P);
    byte(HIGH+P)=17;
    check(byte(HIGH+4*P)==17 && !call(226,HIGH,8*P,1));
    check(!call(226,HIGH,8*P,3));
    byte(HIGH+4*P)=18;
    check(byte(HIGH+P)==17 && !call(226,HIGH+4*P,P,0));
    long child=fork();
    if(!child){
        check(!call(226,HIGH+4*P,P,3) && byte(HIGH+4*P)==18);
        byte(HIGH+4*P)=37;
        byte(HIGH+P)=41;
        check(!call(215,HIGH+2*P,P,0) && !call(215,HIGH+5*P,P,0));
        check(byte(HIGH+P)==41 && byte(HIGH+4*P)==37);
        check(!call(46,f,P,0));
        return 0;
    }
    check(reap(child) && byte(HIGH+P)==41 && !call(226,HIGH+4*P,P,3));
    check(byte(HIGH+4*P)==18 && !call(233,HIGH+4*P,P,4) && byte(HIGH+4*P)==41);
    check(!call(46,f,8*P,0) && !byte(HIGH+2*P) && !byte(HIGH+5*P));
    check(!call(215,HIGH+2*P,P,0));
    struct vma v;
    check(snapshot(m,319) && !find(HIGH+2*P,&v,""));
    check(find(HIGH+3*P,&v,"mixed")==1 && v.offset==2*P && !strcmp(v.mode,"rw-s"));
    check(find(HIGH+4*P,&v,"mixed")==1 && !strcmp(v.mode,"rw-p"));
    check(call(25,f,1033,8)==-16);
    check(!call(215,HIGH,8*P,0) && !call(25,f,1033,8));
    closefd(f);closefd(m);
    return 0;
}
static int reclaim(void){
    const word at=HIGH;
    for(int i=0;i<120;i++){
        check(six(222,at,P,3,0x100022,-1,0)==at && !byte(at));
        byte(at)=13;
        check(!call(226,at,P,0));
        if(i%2)check(!call(233,at,P,4));
        check(!call(215,at,P,0));
    }
    return 0;
}
__attribute__((noinline)) static int deep_stack(void){
    volatile unsigned char data[2<<20];
    for(word i=0;i<sizeof data;i+=P)data[i]=i/P;
    long child=fork();
    if(!child){
        for(word i=0;i<sizeof data;i+=P){
            check(data[i]==(unsigned char)(i/P));
            data[i]=11;
        }
        return 0;
    }
    check(reap(child));
    for(word i=0;i<sizeof data;i+=P)check(data[i]==(unsigned char)(i/P));
    struct vma v;
    long m=open(MAPS);
    check(snapshot(m,911) && find((word)&data[0],&v,"[stack]")==1 && v.end-v.start>=sizeof data);
    // Grow well past the usual 8 MiB only after raising RLIMIT_STACK.
    // No native host policy changes. Both limits belong to this process.
    word limit[2];
    check(!four(261,0,3,0,limit));
    if(limit[1]>=(64UL<<20)){
        limit[0]=64UL<<20;
        check(!four(261,0,3,limit,0));
        word deep=v.end-(40UL<<20);
        *(volatile unsigned char *)deep=93;
        check(snapshot(m,911) && find(deep,&v,"[stack]")==1 && v.start==deep);
        check(!call(179,deep-P,0,0));
        check(snapshot(m,911) && find(deep-P,&v,"[stack]")==1 && v.start==deep-P);
        limit[0]=8UL<<20;
        check(!four(261,0,3,limit,0));
        check(call(179,deep-2*P,0,0)==-14 && *(volatile unsigned char *)deep==93);
    }
    closefd(m);
    return 0;
}
static long table_kb(void){
    long fd=open("/proc/self/status"),kb=-1;
    if(fd<0 || !snapshot(fd,503) || call(57,fd,0,0))return -1;
    char *p=strstr(text,"VmPTE:");
    return p && sscanf(p,"VmPTE: %ld kB",&kb)==1 ? kb : -1;
}
static int terabytes(int accounting){
    const word base=1UL<<40,size=2UL<<40;
    const word offsets[]={0,(2UL<<20)-P,2UL<<20,(1UL<<30)-P,1UL<<30,
                          (1UL<<39)-P,1UL<<39,size-P};
    long initial=table_kb();
    check(initial>0);
    check(six(222,base,size,0,0x104022,-1,0)==base);
    check(!call(226,base,size,3));
    check(!accounting || table_kb()==initial);
    for(word i=0;i<8;i++){
        check(!byte(base+offsets[i]));
        if(i!=2)byte(base+offsets[i])=i+1;
    }
    // Three new L1, five L2 and seven L3 pages, including a zero-only leaf.
    check(!accounting || table_kb()==initial+15*4);
    // Retire more than one batch of empty tables. Keep an adjacent
    // subtree intact and reuse the detached frames in the next round.
    const word gap=base+(2UL<<30),stride=1UL<<30;
    for(word pass=1;pass<=2;pass++){
        for(word i=0;i<65;i++){
            check(!byte(gap+i*stride));
            byte(gap+i*stride)=pass;
        }
        check(!accounting || table_kb()==initial+(15+2*65)*4);
        check(!call(233,gap,65*stride,4));
        check(!accounting || table_kb()==initial+15*4);
    }
    check(!call(226,base,size,0));
    long child=fork();
    if(!child){
        check(!call(226,base,size,3));
        for(word i=0;i<8;i++){
            check(byte(base+offsets[i])==(i==2?0:i+1));
            byte(base+offsets[i])=111;
        }
        check(!call(215,base,size,0));
        return 0;
    }
    check(reap(child) && !call(226,base,size,3));
    for(word i=0;i<8;i++)check(byte(base+offsets[i])==(i==2?0:i+1));
    check(!call(226,base,size,0) && !call(233,base,size,4));
    check(!accounting || table_kb()==initial);
    check(!call(226,base,size,3));
    for(word i=0;i<8;i++)check(!byte(base+offsets[i]));
    check(!call(215,base,size,0));
    check(!accounting || table_kb()==initial);
    return 0;
}
static int windows(void){
    const word edge=12UL<<30,upper=64UL<<30;
    check(fixed(edge-P,P,3,0x22,-1,0)==edge-P);
    check(fixed(upper,P,3,0x22,-1,0)==upper);
    byte(edge-P)=12;
    byte(upper)=64;
    check(fixed(edge-P,2*P,3,0x22,-1,0)<0 && fixed(upper-P,2*P,3,0x22,-1,0)<0);
    check(call(215,edge-P,upper-edge+2*P,0)<0 && call(226,edge-P,2*P,0)<0);
    check(fixed((1UL<<48)-P,2*P,3,0x22,-1,0)<0);
    check(byte(edge-P)==12 && byte(upper)==64);
    check(!call(215,edge-P,P,0) && !call(215,upper,P,0));
    long p=map(16UL<<30,0,0x22,-1,0);
    check(p>0 && (word)p>=upper && !call(215,p,16UL<<30,0));
    return 0;
}
#define label(a,n,s) six(167,0x53564d41,0,a,n,s,0)
static int shmem(long p){
    const char *zero="/dev/zero (deleted)";
    long fd=open(MAPS);
    check(six(222,p,5*P-1,3,0x100021,12345,P)==p);
    check(six(222,p,P,3,0x100021,-1,0)==-17);
    check(map(P,3,0x23,-1,0)==-22 && map(P,3,0x21,-1,1)==-22);
    struct vma v;
    check(snapshot(fd,4096) && find(p,&v,zero)==1);
    check(v.ino && !v.offset && !strcmp(v.mode,"rw-s") && v.end-v.start==5*P);
    word ino=v.ino;
    check(!label(p+P,2*P,"pool") && snapshot(fd,4096));
    check(find(p+P,&v,"[anon_shmem:pool]")==1 && v.ino==ino && v.offset==P);
    check(find(p+3*P,&v,zero)==1 && v.ino==ino && v.offset==3*P);
    byte(p)=20;
    check(!byte(p+P));
    byte(p+2*P)=7;
    check(!call(226,p+2*P,P,0));
    long child=fork();
    if(!child){
        check(byte(p)==20 && !byte(p+P));
        byte(p)=21;
        byte(p+P)=22;
        check(!call(226,p+2*P,P,3) && byte(p+2*P)==7);
        byte(p+2*P)=23;
        int pipe[2];
        check(!call(59,pipe,0,0) && call(64,pipe[1],"copy",4)==4);
        check(call(63,pipe[0],p+3*P,4)==4);
        byte(p+4*P)=25;
        check(!call(233,p,5*P,4) && byte(p)==21 && byte(p+4*P)==25);
        check(!label(p,5*P,0));
        check(fixed(p+P,P,3,0x21,-1,0)==p+P && !byte(p+P));
        byte(p+P)=82;
        check(!call(215,p+2*P,P,0));
        check(snapshot(open(MAPS),4096) && find(p+P,&v,zero)==1 && v.ino!=ino && !v.offset);
        check(find(p+4*P,&v,zero)==1 && v.ino==ino && v.offset==3*P);
        return 0;
    }
    int status;
    check(child>0 && call(260,child,&status,0)==child);
    if(status)return status>>8 ? status>>8 : 254;
    check(byte(p)==21 && byte(p+P)==22);
    check(!call(226,p+2*P,P,1) && byte(p+2*P)==23);
    check(byte(p+3*P)=='c' && byte(p+4*P)==25);
    check(!call(233,p,5*P,4) && byte(p)==21 && byte(p+P)==22 && byte(p+2*P)==23);
    check(snapshot(fd,4096) && find(p+2*P,&v,"[anon_shmem:pool]")==1 && v.offset==2*P);
    check(fixed(p+P,2*P,3,0x22,-1,0)==p+P && !byte(p+P) && !byte(p+2*P));
    check(snapshot(fd,4096) && !strstr(text,"[anon_shmem:pool]"));
    check(byte(p+4*P)==25 && !call(215,p,5*P,0));
    return 0;
}

static int shared_span(void){
    const word n=2UL<<40;
    long p=map(n,3,0x4021,-1,0); // MAP_NORESERVE
    check(p>0);
    word at[]={0,P,(2UL<<20)-P,2UL<<20,1UL<<30,512UL<<30,n-P};
    for(int i=0;i<7;i++)byte(p+at[i])=i+1;
    long child=fork();
    if(!child){
        for(int i=0;i<7;i++){
            check(byte(p+at[i])==i+1);
            byte(p+at[i])+=20;
        }
        check(!call(215,p+P,n-2*P,0));
        check(byte(p)==21 && byte(p+n-P)==27);
        return 0;
    }
    check(reap(child) && !call(233,p,n,4));
    for(int i=0;i<7;i++)check(byte(p+at[i])==i+21);
    check(!call(215,p,n,0));
    return 0;
}

static int shared_wait(long p,int file){
    long q=p;
    if(file){
        long fd=call(279,"words",0,0);
        check(fd>=0 && !call(46,fd,3*P,0));
        check(fixed(p,3*P,3,1,fd,0)==p);
        q=1UL<<38;
        check(fixed(q,2*P,1,1,fd,P)==q);
        closefd(fd);
        p+=P;
    }else check(six(222,p,2*P,3,0x100021,-1,0)==p);
    long child=fork();
    if(!child){
        struct duration limit={2,0};
        byte(p)=1;
        check(!four(98,p+P+12,0,0,&limit));
        return 0;
    }
    check(child>0);
    if(file){
        // Replace the child's wait address in this mm. A wake through
        // the new object must miss, the original read-only alias must hit.
        check(fixed(p,2*P,3,0x21,-1,0)==p);
    }
    for(int i=0;i<100;i++){
        if(byte(q)){
            if(file)check(!call(98,p+P+12,1,1));
            check(!call(98,q+P+12,129,1) && !call(98,q+12,1,1));
            check(!call(233,q+P,P,4));
            long woke=call(98,q+P+12,1,1);
            if(woke==1){check(reap(child));return 0;}
            check(!woke);
        }
        check(!later());
    }
    return 1;
}

static word shared_bytes(void){
    struct {word prefix[6],shared,rest[7];} s;
    return call(179,&s,0,0)?~0UL:s.shared;
}
static int charge(void){
    word base=shared_bytes();
    check(base!=~0UL);
    for(int i=0;i<128;i++){
        long p=map(4*P,3,0x18021,-1,0);
        check(p>0 && shared_bytes()==base);
        byte(p)=1;
        check(!call(233,p,P,4) && shared_bytes()==base+P);
        check(!call(215,p,4*P,0) && shared_bytes()==base);
        p=map(4*P,3,0x8021,-1,0);
        check(p>0 && shared_bytes()==base+4*P);
        check(!call(215,p,4*P,0) && shared_bytes()==base);
    }
    return 0;
}
int main(int argc,char **argv){
    check(argc==2);
    switch(argv[1][0]){
        case 'A':return shmem(0xf000000);
        case 'B':return shmem(1UL<<38);
        case 'C':return shared_span();
        case 'D':return shared_wait(0xf000000,0);
        case 'E':return shared_wait(1UL<<38,0);
        case 'F':return shared_wait(0xf000000,1);
        case 'G':return charge();
        case 'k':return pooled();
        case 'z':return terabytes(0);
        case 'j':return terabytes(1);
        case 'v':return windows();
        case 'a':return attributes();
        case 'b':return wide_archive();
        case 'c':return mixed();
        case 'u':return reclaim();
        case 'g':return deep_stack();
        case 'd':return edits(65536);
        case 's':return edits(96UL<<20);
        case 'f':return files(0);
        case 'w':return files(1);
        case 't':return files(2);
        case 'l':return lifetime();
        case 'm':return mount_maps();
        case 'h':{
            long p=call(214,0,0,0);
            check(p>0 && call(214,p+8192,0,0)==p+8192);
            struct vma v;
            check(snapshot(open(MAPS),4096) && find(p+4096,&v,"[heap]")==1);
            return 0;
        }
        case 'e':{
            check(open(MAPS)==3);
            const char *args[]={"ignored","replaced",0};
            call(221,"/bin/probe",args,0);
            return 220;
        }
        case 'r':check(!call(63,3,text,1));return attributes();
        case 'p':{
            long child=fork();
            if(!child){
                check(!call(146,65534,0,0));
                check(open("/proc/1/maps")==-13);
                return 0;
            }
            check(reap(child));
            return 0;
        }
    }
    return 221;
}
