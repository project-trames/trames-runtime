// SPDX-License-Identifier: GPL-3.0-or-later
#include "arm_probe.h"
#define cwd -100
#define open(p,f) call(56,cwd,p,f)
#define create(p) four(56,cwd,p,66,0600)
#define set(d,p,t,f) four(88,d,p,t,f)
#define stat(d,p,f) four(79,d,p,buf,f)
#define fstat(fd) call(80,fd,buf,0)
#define NOW 1073741823
#define OMIT 1073741822
#define drop(p) call(35,cwd,p,0)
static long buf[16],sx[32];
static const long pair[]={-123,987654321,2012345678,123456789};
static const long omit[]={1,OMIT,2,OMIT};
static const long access_only[]={1,17,2,OMIT};
static const long modify_only[]={3,OMIT,4,29};
static int eq(const long *a,const long *b,int count){
    for(int i=0;i<count;i++)if(a[i]!=b[i])return 0;
    return 1;
}
static int match(long fd){
    if(fstat(fd)||!eq(buf+9,pair,4)||buf[13]<=0)return 0;
    if(six(291,fd,"",4096,0x7ff,sx,0))return 0;
    return eq(sx+8,buf+9,2)&&eq(sx+14,buf+11,2)&&eq(sx+12,buf+13,2);
}
static int basic(void){
    long fd=create("x"),dir=open(".",0);
    check(fd>=0&&dir>=0);
    check(!set(dir,"x",pair,0)&&match(fd));
    check(!stat(cwd,"x",0)&&eq(buf+9,pair,4));
    check(!set(fd,0,modify_only,0));
    check(!fstat(fd)&&eq(buf+9,pair,2)&&eq(buf+11,modify_only+2,2));
    check(!set(fd,"",access_only,4096));
    check(!fstat(fd)&&eq(buf+9,access_only,2)&&eq(buf+11,modify_only+2,2));
    long now[]={0,NOW,1,NOW};
    check(!set(fd,0,now,0)&&!fstat(fd)&&buf[9]>1000000&&eq(buf+9,buf+11,2));
    check(!set(cwd,"x",0,0)&&!fstat(fd)&&eq(buf+9,buf+11,2));
    check(!set(cwd,"",pair,4096)&&match(dir));
    closefd(fd); closefd(dir);
    return 0;
}
static int errors(void){
    long fd=create("x");
    check(fd>=0&&!set(fd,0,pair,0));
    check(!set(-1,1,omit,0xffff));
    check(!set(cwd,"missing",omit,0));
    check(set(fd,0,1,0)==-14);
    check(set(fd,"",pair,0)==-2);
    check(set(-1,0,pair,0)==-9);
    check(set(fd,0,pair,256)==-22);
    check(set(cwd,"x",pair,8)==-22);
    check(set(cwd,"missing",pair,0)==-2);
    long bad[]={1,0,3,1000000000};
    check(set(fd,0,bad,0)==-22);
    bad[3]=-1;
    check(set(fd,0,bad,0)==-22&&match(fd));
    closefd(fd);
    return 0;
}
static int links(void){
    long fd=create("x");
    check(fd>=0&&!call(36,"x",cwd,"s"));
    check(!set(cwd,"s",pair,0)&&match(fd));
    check(!set(cwd,"s",modify_only,256));
    check(!stat(cwd,"s",256)&&eq(buf+11,modify_only+2,2));
    check(match(fd));
    long path=open("s",0x220000);
    check(path>=0 && set(path,0,pair,0)==-9);
    check(!set(path,"",pair,4096)&&match(path));
    check(!drop("s")&&!set(path,"",access_only,4096));
    check(!fstat(path)&&eq(buf+9,access_only,2));
    closefd(path);closefd(fd);
    return 0;
}
static int aliases(void){
    long fd=create("x");
    check(fd>=0&&!six(37,cwd,"x",cwd,"y",0,0));
    check(!set(fd,0,pair,0)&&!stat(cwd,"y",0)&&eq(buf+9,pair,4));
    check(!drop("x")&&!drop("y"));
    long other=create("x");
    check(other>=0&&!set(fd,0,pair,0)&&match(fd));
    check(!fstat(other)&&!eq(buf+9,pair,4));
    closefd(other);closefd(fd);
    return 0;
}
static int notify(void){
    long fd=create("x"),w=call(26,NB,0,0);
    check(fd>=0&&w>=0&&call(27,w,"x",7)>0);
    unsigned record[8];
    check(!set(fd,0,access_only,0)&&call(63,w,record,sizeof(record))==16&&record[1]==1);
    check(!set(fd,0,modify_only,0)&&call(63,w,record,sizeof(record))==16&&record[1]==2);
    check(!set(fd,0,pair,0)&&call(63,w,record,sizeof(record))==16&&record[1]==4);
    check(!set(fd,0,omit,0)&&call(63,w,record,sizeof(record))==-11);
    closefd(w);closefd(fd);
    return 0;
}
static int changes(void){
    long fd=create("x");
    check(fd>=0&&!set(fd,0,pair,0)&&match(fd));
    long old[]={buf[13],buf[14]};
    check(!later()&&!six(7,fd,"user.k","x",1,0,0)&&match(fd));
    check(!eq(old,buf+13,2));
    old[0]=buf[13]; old[1]=buf[14];
    check(!later()&&!call(52,fd,0644,0)&&match(fd));
    check(!eq(old,buf+13,2));
    check(call(64,fd,"z",1)==1&&!fstat(fd)&&eq(buf+9,pair,2)&&!eq(buf+11,pair+2,2));
    check(!set(fd,0,pair,0)&&!call(46,fd,0,0));
    check(!fstat(fd)&&eq(buf+9,pair,2)&&!eq(buf+11,pair+2,2));
    closefd(fd);
    return 0;
}
static int permissions(void){
    long fd=create("x"),other=create("y");
    check(fd>=0&&other>=0&&!call(52,other,0666,0));
    long pid=six(220,17,0,0,0,0,0);
    if(!pid){
        check(!call(146,1234,1234,1234));
        check(set(fd,0,pair,0)==-1);
        check(set(fd,0,0,0)==-13);
        check(!set(other,0,0,0));
        long partial[]={1,OMIT,2,NOW};
        check(set(other,0,partial,0)==-1);
        check(!set(fd,0,omit,0));
        return 0;
    }
    check(reap(pid));
    closefd(fd);closefd(other);
    return 0;
}
static int save(void){
    long fd=create("x"),out=create("saved"),dir=open(".",0);
    check(fd>=0&&out>=0&&dir>=0&&!call(36,"x",cwd,"s"));
    long cold=create("cold");
    check(cold>=0&&four(68,cold,pair,sizeof(pair),8184)==32);
    closefd(cold);
    check(!set(fd,0,pair,0)&&match(fd)&&call(64,out,buf+9,48)==48);
    check(!set(cwd,"s",pair,256)&&!stat(cwd,"s",256)&&call(64,out,buf+9,48)==48);
    check(!set(dir,0,pair,0)&&match(dir)&&call(64,out,buf+9,48)==48);
    closefd(fd);closefd(out);closefd(dir);
    return 0;
}
static int restore(void){
    long fd=open("x",0),in=open("saved",0),dir=open(".",0),saved[18];
    check(fd>=0&&in>=0&&dir>=0&&call(63,in,saved,144)==144);
    check(match(fd)&&eq(buf+9,saved,6));
    check(!stat(cwd,"s",256)&&eq(buf+9,saved+6,6));
    check(match(dir)&&eq(buf+9,saved+12,6));
    // No prior read of this file. Both the page and storage block
    // boundaries split the pair. A cold retry must not duplicate the edit.
    long cold=open("cold",0),w=call(26,NB,0,0);
    check(cold>=0&&w>=0&&call(27,w,"x",4)>0);
    long p=six(222,0,12288,1,2,cold,0);
    check(p>0&&!set(fd,0,p+8184,0)&&match(fd));
    check(call(63,w,buf,128)==16&&call(63,w,buf,128)==-11);
    closefd(cold);closefd(w);
    closefd(fd);closefd(in);closefd(dir);
    return 0;
}
static int pipe_times(void){
    int fds[2];
    check(!call(59,fds,0,0)&&!set(fds[1],0,pair,0)&&match(fds[0]));
    closefd(fds[0]);closefd(fds[1]);
    return 0;
}
int main(int argc,char **argv){
    check(argc==2);
    char k=argv[1][0];
    if(k=='f')return pipe_times();
    if(k=='t'){
        check(!six(40,"tmpfs","a","tmpfs",1,0,0));
        check(set(cwd,"a",pair,0)==-30 && !set(cwd,"a",omit,0));
        check(set(cwd,"bin/probe",pair,0)==-30);
        return 0;
    }
    if(k>='A'&&k<='Z'){
        check(!six(40,"tmpfs","a","tmpfs",0,0,0));
        check(!call(49,"a",0,0));
        k+='a'-'A';
    }else check(!call(49,"tmp",0,0));
    switch(k){
        case 'b':return basic();
        case 'e':return errors();
        case 'l':return links();
        case 'a':return aliases();
        case 'n':return notify();
        case 'c':return changes();
        case 'p':return permissions();
        case 'w':return save();
        case 'r':return restore();
    }
    return 1;
}
