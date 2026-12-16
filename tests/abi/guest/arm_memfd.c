// SPDX-License-Identifier: GPL-3.0-or-later
#include "arm_probe.h"
#define mem(name,f) call(279,name,f,0)
#define get(fd) call(25,fd,1034,0)
#define add(fd,bits) call(25,fd,1033,bits)
#define size(fd,n) call(46,fd,n,0)
#define put(fd,p,n,off) four(68,fd,p,n,off)
#define readat(fd,p,n,off) four(67,fd,p,n,off)
#define map(fd,prot,flags) six(222,0,4096,prot,flags,fd,0)
#define unmap(p) check(!call(215,p,4096,0))
#define open(path,flags) call(56,-100,path,flags)
static char buf[16384];
static word st[16];
static int equal(const char *p,const char *q,int n){
    for(int i=0;i<n;i++)if(p[i]!=q[i])return 0;
    return 1;
}
static int basic(void){
    long fd=mem("an/on",3);
    check(fd==3&&get(fd)==0&&call(25,fd,1,0)==1&&(call(25,fd,3,0)&3)==2);
    check(!call(80,fd,st,0)&&(unsigned)st[2]==0100777&&(st[2]>>32)==0&&!st[6]);
    word ino=st[1];
    check(!call(44,fd,st,0)&&st[0]==0x01021994);
    const char target[]="/memfd:an/on (deleted)";
    check(four(78,-100,"/proc/self/fd/3",buf,64)==sizeof(target)-1&&equal(buf,target,sizeof(target)-1));
    check(call(64,fd,"ok",2)==2);
    long other=mem("an/on",0);
    check(other>=0&&!call(80,other,st,0)&&ino!=st[1]&&!st[6]);
    check(get(other)==1&&add(other,8)==-1);
    long copy=call(23,fd,0,0);
    check(copy>=0&&!call(25,copy,1,0)&&call(62,copy,0,1)==2);
    long ro=open("/proc/self/fd/3",0);
    check(ro>=0&&call(63,ro,buf,2)==2&&equal(buf,"ok",2)&&add(ro,8)==-1);
    closefd(fd);
    check(!add(copy,4)&&get(ro)==4&&get(other)==1);
    closefd(ro);closefd(copy);closefd(other);
    return 0;
}
static int errors(void){
    check(mem(0,0)==-14&&mem(-1,2)==-14&&mem("x",24)==-22&&mem("a",128)==-22);
    for(int i=0;i<250;i++)buf[i]='x';
    check(mem(buf,0)==-22);
    buf[249]=0;
    long fd=mem(buf,2),empty=mem("",2);
    check(fd>=0&&empty>=0&&get(fd)==0&&add(fd,64)==-22&&!get(fd));
    check(get(-1)==-9&&!add(empty,1)&&add(empty,0)==-1);
    int fds[2];
    check(!call(59,fds,0,0)&&get(fds[0])==-22&&add(fds[1],4)==-22);
    long path=open("/proc/self/fd/3",0x200000);
    check(path>=0&&get(path)==-9&&add(path,1)==-9);
    closefd(path);closefd(fd);closefd(empty);closefd(fds[0]);closefd(fds[1]);
    return 0;
}
static int resize(void){
    long fd=mem("size",2);
    check(fd>=0&&!size(fd,9000)&&!add(fd,4));
    check(size(fd,9001)==-1&&put(fd,"x",1,9000)==-1);
    check(put(fd,"a",1,8999)==1&&put(fd,"bb",2,8999)==-1);
    check(readat(fd,buf,1,8999)==1&&buf[0]=='a');
    buf[0]='v';
    struct vector parts[2]={{buf,8192},{buf,809}};
    check(call(66,fd,parts,2)==8192&&call(62,fd,0,1)==8192);
    check(readat(fd,buf,1,0)==1&&buf[0]=='v');
    check(readat(fd,buf,1,8192)==1&&buf[0]==0);
    check(!size(fd,100)&&!add(fd,2)&&get(fd)==6);
    check(size(fd,99)==-1&&!size(fd,100)&&!add(fd,1)&&add(fd,8)==-1&&get(fd)==7);
    closefd(fd);
    return 0;
}
static int mappings(void){
    long fd=mem("mapped",2);
    check(fd>=0&&!size(fd,4096));
    long rw=map(fd,3,1),may=map(fd,1,1),cow=map(fd,3,2);
    check(rw>0&&may>0&&cow>0&&add(fd,12)==-16&&get(fd)==0);
    *(volatile char*)rw='m';
    check(*(volatile char*)may=='m'&&*(volatile char*)cow=='m');
    *(volatile char*)cow='c';
    check(!add(fd,16)&&get(fd)==16&&!size(fd,8192)&&!size(fd,4096));
    check(put(fd,"x",1,0)==-1&&call(64,fd,"x",1)==-1);
    check(map(fd,3,1)==-1&&!call(226,may,4096,3));
    *(volatile char*)may='w';
    check(*(volatile char*)rw=='w'&&*(volatile char*)cow=='c');
    long new=map(fd,1,1);
    check(new>0&&call(226,new,4096,3)==-13&&*(volatile char*)new=='w');
    unmap(rw);
    check(!call(226,may,4096,1)&&add(fd,8)==-16&&get(fd)==16);
    unmap(may);
    check(!add(fd,8)&&get(fd)==24&&map(fd,3,1)==-1);
    long private=map(fd,3,2);
    check(private>0);
    *(volatile char*)private='p';
    check(readat(fd,buf,1,0)==1&&buf[0]=='w'&&!add(fd,1));
    closefd(fd);
    check(*(volatile char*)new=='w'&&*(volatile char*)private=='p');
    unmap(new);unmap(private);unmap(cow);
    return 0;
}
static int executable(void){
    long fd=mem("noexec",8),x=mem("exec",18);
    check(fd>=0&&x>=0&&get(fd)==32&&get(x)==0);
    check(!call(80,fd,st,0)&&(st[2]&0777)==0666);
    check(call(52,fd,0755,0)==-1&&!call(52,fd,0600,0));
    check(call(64,fd,"x",1)==1&&!add(fd,1)&&get(fd)==33);
    check(!size(x,4096));
    long p=map(x,1,1);
    check(p>0&&add(x,32)==-16&&get(x)==0);
    unmap(p);
    check(!add(x,32)&&get(x)==62&&call(52,x,0600,0)==-1);
    check(size(x,0)==-1&&size(x,8192)==-1&&put(x,"x",1,0)==-1);
    closefd(fd);closefd(x);
    return 0;
}
static int child_map(void){
    long fd=mem("child",2);
    int pipe[2];
    check(fd>=0&&!size(fd,4096)&&!call(59,pipe,0,0));
    long p=map(fd,3,1);
    check(p>0);
    long child=six(220,17,0,0,0,0,0);
    check(child>=0);
    if(!child){
        closefd(fd);
        check(call(63,pipe[0],buf,1)==1);
        *(volatile char*)p='z';
        return 0;
    }
    unmap(p);
    check(!later()&&add(fd,8)==-16&&!add(fd,16));
    check(call(64,pipe[1],"a",1)==1&&reap(child));
    check(!add(fd,8)&&readat(fd,buf,1,0)==1&&buf[0]=='z');
    closefd(fd);closefd(pipe[0]);closefd(pipe[1]);
    return 0;
}
struct msg { void *name; word size; struct vector *vec; word n; void *control; word capacity; unsigned flags; };
struct rights { word len; int level,type,fd; };
static int passing(void){
    int p[2];
    check(!four(199,1,1,0,p));
    long fd=mem("passed",2);
    check(fd>=0&&call(64,fd,"ab",2)==2&&!add(fd,8));
    struct vector v={buf,1};
    struct rights r={20,1,1,fd};
    struct msg m={0,0,&v,1,&r,sizeof r,0};
    check(call(211,p[0],&m,0)==1);
    closefd(fd);
    long next=mem("passed",2);
    check(next==fd&&!get(next));
    check(call(212,p[1],&m,0x40000000)==1&&call(25,r.fd,1,0)==1);
    check(get(r.fd)==8&&call(62,r.fd,0,1)==2&&readat(r.fd,buf,2,0)==2&&equal(buf,"ab",2));
    check(put(r.fd,"x",1,0)==-1&&call(64,next,"n",1)==1);
    closefd(r.fd);closefd(next);closefd(p[0]);closefd(p[1]);
    return 0;
}
static int lifetime(void){
    struct info {word prefix[6],shared,rest[7];} s;
    check(!call(179,&s,0,0));
    word base=s.shared;
    long fd=mem("old",2);
    check(fd>=0&&!size(fd,4096));
    long p=map(fd,3,1);
    check(p>0);
    *(volatile char*)p='o';
    closefd(fd);
    check(!call(179,&s,0,0)&&s.shared==base+4096);
    long fresh=mem("old",2);
    check(fresh==fd&&!size(fresh,4096)&&!add(fresh,8));
    check(*(volatile char*)p=='o'&&readat(fresh,buf,1,0)==1&&buf[0]==0);
    unmap(p);
    check(!call(179,&s,0,0)&&s.shared==base);
    closefd(fresh);
    check(!six(40,"tmpfs","a","tmpfs",0,0,0));
    long named=four(56,-100,"a/n",66,0600);
    check(named>=0&&get(named)==1&&add(named,2)==-1);
    closefd(named);
    return 0;
}
static int events(void){
    long fd=mem("watch",2),w=call(26,NB,0,0);
    check(fd==3&&w>=0);
    long wd=call(27,w,"/proc/self/fd/3",1|2|8|32|1024);
    check(wd>0&&!size(fd,4096));
    unsigned event[4];
    check(call(63,w,event,16)==16&&event[0]==wd&&event[1]==2);
    check(put(fd,"u",1,0)==1&&readat(fd,buf,1,0)==1&&call(63,w,event,16)==-11);
    long re=open("/proc/self/fd/3",2);
    check(re>=0&&call(63,w,event,16)==16&&event[1]==32);
    check(put(re,"v",1,0)==1&&call(63,w,event,16)==16&&event[1]==2);
    closefd(re);
    check(call(63,w,event,16)==16&&event[1]==8);
    check(!add(fd,8)&&put(fd,"z",1,0)==-1&&call(63,w,event,16)==-11);
    long copy=call(23,fd,0,0);
    check(copy>=0);
    closefd(fd);
    check(call(63,w,event,16)==-11);
    closefd(copy);
    check(call(63,w,event,16)==16&&event[1]==1024);
    check(call(63,w,event,16)==16&&event[1]==0x8000);
    closefd(w);
    return 0;
}
static int copy_seals(void){
    long a=mem("source",2),b=mem("dest",2);
    check(a>=0&&b>=0&&put(a,"source",6,0)==6);
    check(six(285,a,0,b,0,6,0)==6&&readat(b,buf,6,0)==6&&equal(buf,"source",6));
    check(!add(b,16)&&!call(62,a,0,0)&&!call(62,b,0,0));
    check(six(285,a,0,b,0,6,0)==-1&&!call(62,a,0,1)&&!call(62,b,0,1));
    check(four(71,b,a,0,6)==-1&&!call(62,a,0,1)&&!call(62,b,0,1));
    closefd(a);closefd(b);
    return 0;
}
static int mounts(void){
    check(mem("huge",4)==-22);
    // Charge root, proc and the persistent volume. Internal shmem is
    // independent of the namespace even when it has no free quota.
    long quota=open("/proc/sys/fs/mount-max",1);
    check(quota>=0&&call(64,quota,"131",3)==3);
    closefd(quota);
    for(int i=0;i<128;i++)check(!six(40,"sysfs","a","sysfs",14,0,0));
    check(six(40,"sysfs","a","sysfs",14,0,0)==-28);
    long f=mem("internal",2);
    check(f==3&&call(64,f,"v",1)==1);
    for(int i=0;i<128;i++)check(!call(39,"a",0,0));
    for(int i=0;i<128;i++)check(!six(40,"sysfs","a","sysfs",14,0,0));
    check(six(40,"sysfs","a","sysfs",14,0,0)==-28);
    check(!add(f,8)&&readat(f,buf,1,0)==1&&buf[0]=='v');
    closefd(f);
    return 0;
}
static int recycle(void){
    // Fill several words of the reclamation bitmap. A second OFD on
    // the first inode survives closing the entire original set.
    long first=mem("0",2);
    check(first==3&&call(64,first,"p",1)==1);
    long ro=open("/proc/self/fd/3",0);
    check(ro==4);
    for(int i=5;i<150;i++)check(mem("x",2)==i&&put(i,"!",1,0)==1);
    closefd(first);
    check(!call(436,5,149,0));
    check(!call(80,ro,st,0)&&st[8]==8);
    check(!call(44,ro,st,0)&&st[0]==0x01021994&&st[10]==32);
    check(!(st[2]|st[3]|st[4]|st[5]|st[6]));
    for(int i=0;i<4200;i++){
        long fresh=mem("0",2);
        check(fresh==3&&get(fresh)==0&&call(62,fresh,0,2)==0);
        closefd(fresh);
    }
    check(readat(ro,buf,1,0)==1&&buf[0]=='p');
    closefd(ro);
    return 0;
}
// Cross 65535 simultaneously live shared frames. The sparse mapping,
// duplicate view and child must keep the same frames until the last release.
static int large(void){
    const long bytes=272L<<20;
    long fd=mem("large",2);
    check(fd>=0 && !size(fd,bytes));
    long base=six(222,0,bytes,3,1,fd,0);
    check(base>0);
    volatile unsigned *p=(volatile unsigned *)base;
    for(long i=0;i<bytes/4096;i++)p[i*1024]=i+17;
    long off=65535L*4096;
    long alias=six(222,0,8192,3,1,fd,off);
    check(alias>0);
    volatile unsigned *a=(volatile unsigned *)alias;
    check(a[0]==65552 && a[1024]==65553);
    long child=six(220,17,0,0,0,0,0);
    check(child>=0);
    if(!child){
        a[1024]=42;
        return p[off/4]==65552 && p[off/4+1024]==42 ? 0 : 1;
    }
    check(reap(child) && p[off/4+1024]==42);
    check(readat(fd,buf,4,off+4096)==4 && buf[0]==42);
    check(!size(fd,off) && !size(fd,bytes));
    check(a[0]==0 && a[1024]==0 && p[off/4-1024]==65551);
    check(!call(215,alias,8192,0) && !call(215,base,bytes,0));
    closefd(fd);
    return 0;
}
// Under a deliberately small provider grant, an oversized fixed replacement
// must return its partially acquired pins without touching the old mapping.
static int pressure(void){
    const long bytes=2L<<20;
    long fd=mem("pressure",2);
    check(fd>=0 && !size(fd,bytes));
    long base=six(222,0,bytes,3,34,-1,0);
    check(base>0);
    volatile unsigned char *p=(volatile unsigned char *)base;
    p[0]=11;
    p[bytes-1]=22;
    for(int wave=0;wave<3;wave++){
        check(six(222,base,bytes,3,17,fd,0)==-12);
        check(p[0]==11 && p[bytes-1]==22);
        long tmp=six(222,0,bytes/2,3,1,fd,0);
        check(tmp>0 && !*(volatile unsigned char *)tmp);
        *(volatile unsigned char *)tmp=99;
        check(!call(215,tmp,bytes/2,0) && !size(fd,0) && !size(fd,bytes));
    }
    check(!call(215,base,bytes,0));
    closefd(fd);
    return 0;
}
static int launch(void){
    long file=mem("elf",19),src=open("/bin/probe",0);
    check(file==3&&src==4);
    for(;;){
        long n=call(63,src,buf,sizeof(buf));
        check(n>=0);
        if(!n)break;
        check(call(64,file,buf,n)==n);
    }
    closefd(src);
    check(!add(file,32)&&get(file)==62);
    long keep=call(23,file,0,0);
    check(keep==4);
    char *argv[]={"/proc/self/fd/3","z",0};
    long nx=mem("noexec",8);
    check(nx==5&&call(221,"/proc/self/fd/5",argv,0)==-13);
    closefd(nx);
    // Hold every process until its siblings exist. Concurrent execs
    // must not select staging storage by a fixed physical segment id.
    int gate[2];
    long children[32];
    check(!call(59,gate,CE,0));
    for(int i=0;i<32;i++){
        long child=call(220,17,0,0);
        check(child>=0);
        if(!child){
            check(call(63,gate[0],buf,1)==1);
            call(221,argv[0],argv,0);
            return 250;
        }
        children[i]=child;
    }
    check(call(64,gate[1],buf,32)==32);
    for(int i=0;i<32;i++)check(reap(children[i]));
    closefd(gate[0]);closefd(gate[1]);
    call(221,argv[0],argv,0);
    return 251;
}
int main(int argc,char **argv){
    check(argc==2);
    switch(argv[1][0]){
        case 'g':return large();
        case 'h':return pressure();
        case 'b':return basic();
        case 'e':return errors();
        case 's':return resize();
        case 'm':return mappings();
        case 'x':return executable();
        case 'f':return child_map();
        case 'p':return passing();
        case 'l':return lifetime();
        case 'i':return events();
        case 'c':return copy_seals();
        case 'q':return recycle();
        case 't':return mounts();
        case 'u':return launch();
        case 'z':
            check(get(3)==-9&&get(4)==62);
            closefd(4);
            return 0;
        case 'w':{
            long fd=four(56,-100,"tmp/cold",66,0600);
            check(fd>=0&&put(fd,"cross-page",11,8188)==11);
            closefd(fd);
            return 0;
        }
        case 'r':{
            long fd=open("tmp/cold",0);
            long p=six(222,0,12288,1,2,fd,0);
            check(fd==3&&p>0&&mem(p+8188,3)==4);
            const char target[]="/memfd:cross-page (deleted)";
            check(four(78,-100,"/proc/self/fd/4",buf,64)==sizeof(target)-1&&equal(buf,target,sizeof(target)-1));
            closefd(4);closefd(fd);
            return 0;
        }
    }
    return 1;
}
