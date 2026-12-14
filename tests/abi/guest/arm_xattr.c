// SPDX-License-Identifier: GPL-3.0-or-later
#include "arm_probe.h"
#define cwd -100
#define key "user.k"
#define create(p) four(56,cwd,p,66,0600)
#define open(p,f) call(56,cwd,p,f)
#define set(n,p,k,v,s,f) six(n,p,k,v,s,f,0)
#define get(n,p,k,v,s) four(n,p,k,v,s)
#define drop(p) call(35,cwd,p,0)
#define mount(t,f) six(40,t,"a",t,f,0,0)
static unsigned char buf[65536];
static const unsigned char value[]={0,3,0,255};
struct args { word at; unsigned size, flags; word extra; };
static int basic(void){
    long fd=create("x");
    check(fd>=0);
    check(get(8,"x",key,0,0)==-61);
    check(set(5,"x",key,0,0,2)==-61);
    check(!set(5,"x",key,value,4,1));
    check(set(6,"x",key,0,0,1)==-17);
    check(get(9,"x",key,0,0)==4);
    check(get(10,fd,key,buf,3)==-34);
    check(get(10,fd,key,buf,4)==4 && buf[1]==3 && buf[3]==255);
    check(call(11,"x",0,0)==7);
    check(call(12,"x",buf,6)==-34);
    check(call(13,fd,buf,7)==7 && buf[0]=='u' && buf[5]=='k' && !buf[6]);
    check(!set(7,fd,key,0,0,2));
    check(!get(8,"x",key,0,0));
    check(!call(14,"x",key,0));
    check(call(16,fd,key,0)==-61);
    check(!set(6,"x",key,value,4,0));
    check(!call(15,"x",key,0));
    check(!call(13,fd,0,0));
    closefd(fd);
    return 0;
}
static int aliases(void){
    long fd=create("x");
    check(fd>=0 && !call(36,"x",cwd,"s"));
    check(!set(5,"s",key,"v",1,1));
    check(set(6,"s",key,"z",1,0)==-1);
    check(get(9,"s",key,0,0)==-61 && !call(12,"s",0,0));
    check(!six(37,cwd,"x",cwd,"y",0,0));
    check(!four(38,cwd,"y",cwd,"z"));
    check(get(8,"z",key,buf,1)==1 && buf[0]=='v');
    check(!drop("x")&&!drop("z"));
    check(!set(7,fd,key,"a",1,2));
    long other=create("x");
    check(other>=0 && get(10,other,key,0,0)==-61);
    check(get(10,fd,key,buf,1)==1 && buf[0]=='a');
    check(!call(16,fd,key,0));
    closefd(other);closefd(fd);
    return 0;
}
static int at(void){
    long dir=open(".",0),fd=create("x");
    struct args arg={(word)value,4,1,0};
    check(fd>=0 && dir>=0);
    check(!six(463,dir,"x",0,key,&arg,16));
    check(six(464,dir,"x",0,key,&arg,16)==-22);
    arg.flags=0;arg.at=(word)buf;
    check(six(464,fd,"",4096,key,&arg,24)==4 && buf[3]==255);
    check(six(465,dir,"x",256,buf,sizeof(buf),0)==7);
    check(!four(466,fd,"",4096,key));
    check(six(463,dir,"x",0,key,&arg,15)==-22);
    check(six(463,dir,"x",0,key,&arg,4097)==-7);
    arg.extra=1;
    check(six(463,dir,"x",0,key,&arg,24)==-7);
    check(six(465,dir,"x",4,0,0,0)==-22);
    check(call(36,"x",cwd,"s")==0);
    check(six(463,dir,"s",256,key,&arg,16)==-1);
    long path=open("x",0x200000);
    check(path>=0 && call(13,path,0,0)==-9);
    check(six(465,path,"",4096,0,0,0)==-9);
    closefd(path); closefd(dir); closefd(fd);
    return 0;
}
static int errors(void){
    long fd=create("x");
    check(fd>=0);
    check(set(7,fd,key,0,1,0)==-14);
    check(set(7,fd,key,buf,65537,0)==-7);
    check(set(7,fd,key,buf,1,4)==-22);
    check(get(10,fd,"",0,0)==-34);
    for(int i=0;i<256;i++)buf[i]='a';
    check(get(10,fd,buf,0,0)==-34);
    check(!set(7,fd,key,value,4,0));
    check(get(10,fd,key,0,4)==-14);
    check(call(13,fd,0,32)==-14);
    closefd(fd);
    check(get(10,fd,key,buf,4)==-9);
    return 0;
}
static int permissions(void){
    long fd=create("x");
    check(fd>=0 && !set(7,fd,"trusted.hidden",value,4,0));
    check(!set(7,fd,key,value,4,0));
    long child=six(220,17,0,0,0,0,0);
    if(!child){
        check(!call(146,1234,1234,1234));
        check(call(13,fd,0,0)==7);
        check(get(10,fd,"trusted.hidden",0,0)==-61);
        check(call(16,fd,"trusted.hidden",0)==-1);
        check(get(10,fd,key,0,0)==-13);
        check(set(7,fd,key,value,4,0)==-13);
        return 0;
    }
    check(!later()&&reap(child));
    check(call(13,fd,0,0)==22);
    closefd(fd);
    return 0;
}
static int big(char k){
    long fd=k=='r'?open("x",0):create("x");
    check(fd>=0);
    for(unsigned i=0;i<65536;i++)buf[i]=i%239;
    if(k!='r'){
        check(!set(7,fd,key,buf,65529,0));
        check(set(7,fd,key,buf,65536,2)==-28);
        if(k=='w'){
            check(!set(5,".",key,value,4,0));
            check(!call(46,fd,16384,0));
        }
    }else{
        check(get(8,".",key,0,0)==4);
        long p=six(222,0,16384,3,2,fd,0);
        check(p>0 && get(10,fd,key,p,0)==65529);
        check(get(8,"x",key,p,16384)==-34);
        check(!set(5,".","user.cold",value,4,0));
        check(get(8,".","user.cold",p,4)==4 && ((unsigned char*)p)[3]==255);
        check(!set(5,".","user.input",p+8192,8,0));
    }
    buf[65528]=0;
    check(get(10,fd,key,buf,sizeof(buf))==65529);
    for(unsigned i=0;i<65529;i++)check(buf[i]==i%239);
    closefd(fd);
    return 0;
}
static int watch(void){
    long fd=create("x"),w=call(26,NB,0,0);
    check(fd>=0&&w>=0&&call(27,w,"x",4)>0);
    check(!set(7,fd,key,value,4,1));
    check(call(63,w,buf,64)==16 && buf[4]==4);
    check(set(7,fd,key,value,4,1)==-17);
    check(call(63,w,buf,64)==-11);
    check(!call(14,"x",key,0));
    check(call(63,w,buf,64)==16 && buf[4]==4);
    closefd(w);closefd(fd);
    return 0;
}
// The two address spaces use the same virtual buffer. A completion IRQ
// may arrive while the other process owns the CPU.
static int delayed(void){
    check(!mount("tmpfs",0));
    long local=create("a/local"),fd=create("tmp/x");
    check(local>=0&&fd>=0);
    check(!set(7,fd,"user.parent","P",1,1));
    check(!set(7,fd,"user.child","C",1,1));
    long child=six(220,17,0,0,0,0,0);
    check(child>=0);
    if(!child){
        check(!later());
        check(!set(7,local,key,value,4,1));
        check(get(10,local,key,buf,4)==4 && buf[3]==255);
        check(get(10,fd,"user.child",buf,1)==1 && buf[0]=='C');
        return 0;
    }
    check(get(10,fd,"user.parent",buf,1)==1 && buf[0]=='P');
    check(reap(child) && buf[0]=='P');
    check(get(10,local,key,0,0)==4);
    closefd(local);closefd(fd);
    return 0;
}
static int policy(void){
    check(!mount("tmpfs",1));
    check(set(5,"a",key,value,4,0)==-30);
    check(set(5,"bin/probe",key,value,4,0)==-30);
    check(get(8,"bin/probe","security.capability",0,0)==-61);
    check(!call(11,"bin/probe",0,0));
    check(!call(39,"a",0,0) && !mount("tmpfs",0));
    long fd=create("a/x");
    check(fd>=0);
    check(set(7,fd,"security.capability",value,4,0)==-95);
    check(set(7,fd,"system.posix_acl_access",value,4,0)==-95);
    check(!call(13,fd,0,0));
    closefd(fd);
    return 0;
}
static int group(void){
    check(!mount("cgroup2",0));
    check(!call(34,cwd,"a/g",0755));
    long fd=open("a/g",0);
    check(fd>=0 && !set(7,fd,"trusted.invocation_id",value,4,0));
    check(get(8,"a/g","trusted.invocation_id",buf,4)==4 && buf[3]==255);
    check(!call(35,cwd,"a/g",512));
    check(!call(34,cwd,"a/g",0755));
    check(!call(11,"a/g",0,0));
    closefd(fd);
    return 0;
}
int main(int argc,char **argv){
    check(argc==2);
    char k=argv[1][0];
    if(k=='g')return group();
    if(k=='d')return delayed();
    if(k=='s')return policy();
    if(k>='A'&&k<='Z'){
        check(!mount("tmpfs",0));
        check(!call(49,"a",0,0));
        k+='a'-'A';
    }else check(!call(49,"tmp",0,0));
    switch(k){
        case 'b':return basic();
        case 'l':return aliases();
        case 'e':return errors();
        case 'a':return at();
        case 'p':return permissions();
        case 'i':return watch();
        default:return big(k);
    }
}
