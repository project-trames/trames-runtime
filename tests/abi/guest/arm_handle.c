// SPDX-License-Identifier: GPL-3.0-or-later
#include "arm_probe.h"
#define cwd -100
#define pathfd 0x200000
#define empty 0x1000
#define fid 0x200
#define follow 0x400
#define get(d,p,h,m,f) six(264,d,p,h,m,f,0)
#define use(d,h,f) call(265,d,h,f)
#define open(p,f) four(56,cwd,p,f,0644)
#define mount(k,p) six(40,k,p,k,0,0,0)
#define bind(p,q) six(40,p,q,0,4096,0,0)
#define mk(p) call(34,cwd,p,0755)
#define rm(p,f) call(35,cwd,p,f)
#define rename(p,q) four(38,cwd,p,cwd,q)
#define statfd(fd) call(80,fd,st,0)
struct handle {unsigned size,type,raw[32];};
static struct handle h={.size=128},j={.size=128};
static word mid,st[16],sx[32];
static int same(void){
    if(h.size!=j.size||h.type!=j.type)return 0;
    for(unsigned i=0;i<h.size/4;i++)if(h.raw[i]!=j.raw[i])return 0;
    return 1;
}
static word ino(const unsigned *p){return p[0]|((word)p[1]<<32);}
static int abi(void){
    long fd=open("a/x",66);
    check(fd>=0&&!statfd(fd));
    mid=~0UL;h.size=0;h.raw[0]=77;
    check(get(cwd,"a/x",&h,&mid,0)==-75&&h.size==12&&h.type==255&&h.raw[0]==77);
    check(!six(291,fd,"",empty,0x1000,sx,0)&&(mid>>32)==0xffffffff&&(unsigned)mid==sx[18]);
    h.size=11;
    check(get(cwd,"a/x",&h,&mid,0)==-75&&h.raw[0]==77);
    check(!get(cwd,"a/x",&h,&mid,1)&&h.size==12&&h.type==1&&ino(h.raw+1)==st[1]);
    check(!six(291,fd,"",empty,0x4000,sx,0)&&mid==sx[18]);
    check(!get(fd,"",&j,&mid,empty|fid)&&same());
    check(get(cwd,"a/x",&j,&mid,2)==-95);
    check(!call(36,"x",cwd,"a/link"));
    check(!get(cwd,"a/link",&j,&mid,follow)&&same());
    check(!get(cwd,"a/link",&j,&mid,0)&&!same());
    closefd(fd);
    return 0;
}
static int errors(void){
    h.size=129;
    check(get(cwd,"a",&h,&mid,0)==-22);
    check(get(cwd,"not-there",0,0,0x100)==-22);
    check(get(cwd,"a",&h,&mid,2|fid)==-22&&get(cwd,"a",&h,&mid,2|empty)==-22);
    check(get(cwd,"",0,0,0)==-2&&get(cwd,0,0,0,empty)==-14);
    check(get(-1,"a",&h,&mid,0)==-9&&get(cwd,"a",0,&mid,0)==-14);
    h.size=128;
    check(get(cwd,"a",&h,0,0)==-14&&h.size==128);
    check(get(cwd,"missing",&h,&mid,0)==-2);
    check(use(-1,0,0)==-14);
    h.size=0;
    check(use(-1,&h,0)==-22);
    h.size=129;
    check(use(cwd,&h,0)==-22);
    h.size=8;h.type=0x40000;
    check(use(cwd,&h,0)==-22);
    h.type=1;h.size=128;
    check(use(-1,&h,0)==-9);
    long only=open("a",pathfd);
    check(only>=0&&!get(only,"",&h,&mid,empty)&&use(only,&h,0)==-9);
    closefd(only);
    return 0;
}
static int reopen(void){
    long d=open("a",0),fd=open("a/x",66);
    check(d>=0&&fd>=0&&call(64,fd,"xyz",3)==3);
    check(!get(d,"x",&h,&mid,0));
    check(!six(37,d,"x",d,"y",0,0)&&!rename("a/x","a/z"));
    check(!get(d,"y",&j,&mid,0)&&same()&&!rm("a/z",0));
    long copy=use(d,&h,CE);
    char buf[3];
    check(copy>=0);
    check(call(25,copy,1,0)==1);
    check(call(63,copy,buf,3)==3&&buf[0]=='x');
    check(call(62,fd,0,1)==3);
    check(use(d,&h,0x4000)==-20);
    closefd(copy);
    copy=use(d,&h,0x201);
    check(copy>=0&&!statfd(fd)&&!st[6]);
    closefd(copy);
    check(!call(36,"y",d,"link")&&!get(d,"link",&j,&mid,0));
    check(use(d,&j,0)==-40);
    copy=use(d,&j,pathfd);
    check(copy>=0&&!statfd(copy)&&(st[2]&0170000)==0120000);
    closefd(copy);
    check(!rm("a/y",0));
    copy=use(d,&h,0);
    check(copy>=0&&!statfd(copy)&&!(st[2]>>32));
    closefd(copy);closefd(fd);
    long other=open("a/y",66);
    check(other>=0&&use(d,&h,0)==-116);
    closefd(other);closefd(d);
    return 0;
}
static int denied(void){
    long d=open("a",0);
    check(d>=0&&!get(d,"",&h,&mid,empty));
    long child=call(220,17,0,0);
    if (!child){
        unsigned header[]={0x20080522,0}, data[6];
        check(!call(90,header,data,0));
        data[0]&=~(1u<<2);
        check(!call(91,header,data,0));
        check(use(d,&h,0)==-1&&use(d,&h,pathfd)==-1);
        check(!get(d,"",&j,&mid,empty)&&same());
        return 0;
    }
    check(reap(child));
    long copy=use(d,&h,0x4000);
    check(copy>=0);
    closefd(copy);closefd(d);
    return 0;
}
static int groups(const char *p){
    long d=open(p,0);
    check(d>=0&&!statfd(d)&&!get(d,".",&h,&mid,0));
    check(h.type==254&&h.size==8&&ino(h.raw)==st[1]);
    check(!get(d,".",&j,&mid,2)&&j.type==0x300fe&&ino(j.raw)==st[1]);
    long copy=use(d,&j,pathfd);
    check(copy>=0&&!statfd(copy)&&st[1]==ino(h.raw));
    closefd(copy);closefd(d);
    return 0;
}
static int cgroup(void){
    check(!mount("cgroup2","a")&&!mk("a/job")&&!mk("a/other"));
    check(!groups("a/job"));
    long d=open("a",0),other=open("a/other",0);
    check(get(d,"job",&h,&mid,2)==0&&use(other,&h,pathfd)==-116);
    check(!get(d,"job/cgroup.procs",&j,&mid,0));
    long f=use(d,&j,0);
    check(f>=0&&call(63,f,st,128)==0);
    closefd(f);
    check(!rm("a/job",512)&&!mk("a/job"));
    check(use(d,&h,0)==-116&&use(d,&j,0)==-116);
    check(!get(d,"job",&h,&mid,0)&&!bind("a/job","b"));
    long v=open("b",0);
    check(v>=0&&!get(v,"",&j,&mid,empty)&&same());
    closefd(v);closefd(d);closefd(other);
    return 0;
}
static int views(void){
    check(!mk("a/sub")&&!bind("a/sub","b")&&!mount("tmpfs","c"));
    long v=open("b",0),d=open("a",0),other=open("c",0);
    long fd=open("b/x",66);
    word m=0;
    check(fd>=0&&!get(v,"x",&h,&mid,0)&&!get(d,"sub/x",&j,&m,0)&&same()&&m!=mid);
    check(use(other,&h,0)==-116);
    long f=use(v,&h,2);
    check(f>=0&&call(64,f,"z",1)==1);
    check(six(40,0,"b",0,4096|32|1,0,0)==-16);
    closefd(f);
    check(six(40,0,"b",0,4096|32|1,0,0)==-16);
    closefd(fd);
    fd=open("b/x",0);
    check(fd>=0 && !six(40,0,"b",0,4096|32|1,0,0));
    check(use(v,&h,2)==-30);
    check(!rename("a/sub/x","a/moved")&&use(v,&h,0)==-116);
    f=use(d,&h,0);
    check(f>=0);
    closefd(f);closefd(fd);closefd(d);closefd(other);closefd(v);
    check(!call(39,"b",0,0)&&!call(39,"a",0,0)&&!mount("tmpfs","a"));
    d=open("a",0);
    check(d>=0&&use(d,&h,0)==-116);
    closefd(d);
    return 0;
}
static int identity(void){
    check(get(cwd,"/bin/probe",&h,&mid,0)==-95);
    check(!get(cwd,"/bin/probe",&h,&mid,fid)&&h.type==0x81&&h.size==12);
    check(use(cwd,&h,0)==-116);
    check(!mount("sysfs","a")&&!groups("a/devices"));
    long fd=call(279,"anon",0,0);
    h.size=128;
    check(fd>=0&&!get(fd,"",&h,&mid,empty));
    long f=use(fd,&h,2);
    check(f>=0&&call(64,f,"A",1)==1&&!statfd(fd)&&st[6]==1);
    closefd(f);closefd(fd);
    return 0;
}
static int limits(void){
    long d=open("a",0);
    check(d>=0&&!get(d,".",&h,&mid,0));
    j=h;j.raw[0]^=1;
    check(use(d,&j,0)==-116);
    j=h;j.size=4;
    check(use(d,&j,0)==-116);
    long p=six(222,0,8192,3,0x22,-1,0);
    check(p>0&&!call(226,p+4096,4096,0));
    struct handle *q=(void*)(p+4088);
    q->size=0;
    check(get(d,".",q,&mid,0)==-75&&q->size==12);
    check(get(d,".",q,&mid,0)==-14&&use(d,q,0)==-14);
    q=(void*)(p+4096-20);q->size=128;
    check(!get(d,".",q,&mid,0));
    long f=use(d,q,pathfd);
    check(f>=0);
    closefd(f);closefd(d);
    return 0;
}
static int notification(void){
    long d=open("a",0),fd=open("a/file",66);
    check(d>=0&&fd>=0);
    long watch=call(26,NB,0,0);
    long wd=call(27,watch,"a/file",32|16);
    check(watch>=0&&wd>=0);
    check(!get(fd,"",&h,&mid,empty)&&!call(49,"a",0,0));
    long copy=use(cwd,&h,0);
    check(copy>=0);
    closefd(copy);
    unsigned record[8];
    check(call(63,watch,record,32)==32);
    check(record[0]==(unsigned)wd&&record[1]==32&&record[4]==(unsigned)wd&&record[5]==16);
    closefd(watch);closefd(fd);closefd(d);
    return 0;
}
static int controller(void){
    check(!mount("cgroup2","a")&&!mk("a/job"));
    long d=open("a",0),fd=open("a/cgroup.subtree_control",1);
    check(d>=0&&fd>=0&&call(64,fd,"+pids",5)==5);
    closefd(fd);
    check(!get(d,"job/pids.max",&h,&mid,0));
    long target=use(d,&h,1);
    check(target>=0&&call(64,target,"7",1)==1);
    closefd(target);
    fd=open("a/cgroup.subtree_control",1);
    check(fd>=0&&call(64,fd,"-pids",5)==5);
    closefd(fd);
    check(use(d,&h,0)==-116);
    fd=open("a/cgroup.subtree_control",1);
    check(fd>=0&&call(64,fd,"+pids",5)==5);
    closefd(fd);
    check(use(d,&h,0)==-116&&!get(d,"job/pids.max",&j,&mid,0)&&!same());
    closefd(d);
    return 0;
}
static int cold(char c){
    if(c=='w'){
        long fd=open("tmp/blob",66);
        check(fd>=0&&!get(cwd,"a",&h,&mid,0)&&four(68,fd,&h,128,8188)==128);
        check(four(68,fd,&h,20,16376)==20);
        // The 8-byte header and the 16-byte kernfs result end exactly
        // at block boundaries. Nothing in the next block may be read.
        h.size=8;
        check(four(68,fd,&h,20,24568)==20);
        h.size=128;
        check(four(68,fd,&h,20,32752)==20);
        closefd(fd);
        return 0;
    }
    long fd=open("tmp/blob",0),d=open("a",0);
    if(c=='f'){
        check(fd>=0&&!get(cwd,"tmp/blob",&h,&mid,fid)&&!statfd(fd));
        check(ino(h.raw)==st[1]&&h.type==0x81&&use(fd,&h,0)==-116);
        check(!get(fd,"",&j,&mid,fid|empty)&&same());
        check(get(fd,"",&j,&mid,empty)==-95);
        closefd(fd);closefd(d);
        return 0;
    }
    long p=six(222,0,36864,3,2,fd,0);
    check(fd>=0&&d>=0&&p>0);
    struct handle *q=(void*)(p+8188);
    if(c=='b'){
        q=(void*)(p+24568);
        check(get(d,".",q,&mid,0)==-75&&q->size==12&&q->type==255);
    }else if(c=='k'){
        q=(void*)(p+32752);
        check(!mount("cgroup2","b"));
        check(!get(cwd,"b",q,&mid,0)&&q->size==8&&q->type==254);
    }else if(c=='z'){
        check(get(d,"absent",q,&mid,0)==-2);
    }else if(c=='d'){
        q=(void*)(p+16376);
        check(use(-1,q,0)==-9&&!call(146,1000,0,0));
        check(use(d,q,0)==-1);
    }else if(c=='r'){
        check(!get(d,".",q,&mid,0));
        long f=use(d,q,pathfd);
        check(f>=0&&!statfd(f)&&ino(q->raw+1)==st[1]);
        closefd(f);
    }else{
        // Recreated tmpfs at the same mount slot. No handle survives boot.
        check(use(d,q,0)==-116);
    }
    closefd(fd);closefd(d);
    return 0;
}
int main(int argc,char **argv){
    check(argc==2);
    char k=argv[1][0];
    if(k=='g')return groups("/sys/fs/cgroup");
    if(k=='c')return cgroup();
    if(k=='t')return controller();
    if(k=='i')return identity();
    if(argv[1][1]=='n')check(!mk("a"));
    else check(!mount("tmpfs","a"));
    switch(k){
    case 'n':return notification();
    case 'a':return abi();
    case 'e':return errors();
    case 'o':return reopen();
    case 'p':return denied();
    case 'v':return views();
    case 'l':return limits();
    case 'w':case 'r':case 's':case 'd':case 'f':
    case 'b':case 'k':case 'z':return cold(k);
    }
    return later()?2:1;
}
