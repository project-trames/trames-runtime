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
int main(int argc,char **argv){
    check(argc==2);
    switch(argv[1][0]){
        case 'a':return attributes();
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
