// SPDX-License-Identifier: GPL-3.0-or-later
#include "arm_probe.h"
extern int memcmp(const void *,const void *,word);
#define sys "/proc/sys/kernel/random/"
#define boot sys "boot_id"
#define random "/dev/random"
#define urandom "/dev/urandom"
#define open(p,f) four(56,-100,p,f,0600)
#define read(d,p,n) call(63,d,p,n)
#define write(d,p,n) call(64,d,p,n)
#define pread(d,p,n,o) four(67,d,p,n,o)
#define ioctl(d,c,p) call(29,d,c,p)
#define get(p,n,f) call(278,p,n,f)
#define fork() call(220,17,0,0)
#define entropy 0x80045200
#define add 0x40085203
#define count 0x40045201
static unsigned char data[16384],out[16384];
static word st[16];

static int io(int which){
    const char *path=which?urandom:random;
    long fd=open(path,2|NB|CE);
    check(fd>=0 && call(25,fd,1,0)==1 && !call(80,fd,st,0));
    check((st[2]&0170777)==0020666 && st[4]==(word)(0x108+which));
    check(call(62,fd,12,2)==0 && call(62,fd,12,7)==-22 && call(82,fd,0,0)==-22);
    check(read(fd,0,0)==0 && write(fd,0,0)==0);
    check(read(fd,data,8193)==8193 && memcmp(data,out,8193));
    check(write(fd,data,8193)==8193 && pread(fd,out,8193,19)==8193);
    check(memcmp(data,out,8193) && memcmp(out,out+4096,4096));
    check(four(68,fd,out,8193,12)==8193 && pread(fd,out,1,-1)==-22);
    check(read(fd,0,8)==-14 && write(fd,0,8)==-14);
    check(call(25,fd,4,0x10000)==-22 && open(path,0x10000)==-22);
    long r=open(path,0),w=open(path,1),p=open(path,0x200000);
    check(r>=0 && w>=0 && p>=0 && write(r,data,1)==-9 && read(w,out,1)==-9);
    check(read(p,out,1)==-9 && ioctl(p,entropy,out)==-9);
    int n=-1;
    check(!ioctl(fd,entropy,&n) && n==256 && ioctl(fd,entropy,0)==-14);
    check(ioctl(fd,0x80085202,&n)==-22 && ioctl(fd,0x541b,&n)==-22);
    return 0;
}

static int vectors(void){
    long fd=open(urandom,2);
    struct vector v[]={{data,33},{0,0},{data+33,8192}};
    check(fd>=0 && call(65,fd,v,3)==8225 && memcmp(data,out,33) && memcmp(data+33,out,8192));
    check(call(66,fd,v,3)==8225 && call(65,fd,v,0)==0 && call(66,fd,v,1025)==-22);
    v[2].at=0;
    check(call(65,fd,v,3)==33 && call(66,fd,v,3)==33);
    long m=call(279,"seed",0,0);
    check(m>=0 && write(m,data,32)==32 && call(62,m,0,0)==0);
    check(four(71,fd,m,0,32)==32 && call(62,m,0,1)==32);
    return 0;
}

static int poll_devices(void){
    long ep=call(20,0,0,0),r=open(random,2),u=open(urandom,2),b=open(boot,0);
    check(ep>=0 && r>=0 && u>=0 && b>=0);
    struct pollfd p[]={{r,0x145,0},{u,0x145,0},{b,0x145,0}};
    struct duration zero={0};
    check(six(73,p,3,&zero,0,8,0)==3);
    check(p[0].ready==0x41 && p[1].ready==0x145 && p[2].ready==0x145);
    struct event e={0x80000005,24},v;
    check(ctl(ep,1,u,&e)==-1 && !ctl(ep,1,r,&e));
    check(wait(ep,&v,1,0)==1 && v.mask==1 && v.data==24 && !wait(ep,&v,1,0));
    check(!ctl(ep,1,b,&e) && wait(ep,&v,1,0)==1 && v.mask==5);
    return 0;
}

static int uuid(const unsigned char *p){
    for(int i=0;i<36;i++){
        unsigned c=p[i];
        if(i==8 || i==13 || i==18 || i==23){if(c!='-')return 0;}
        else if(!((c>='0' && c<='9') || (c>='a' && c<='f')))return 0;
    }
    return p[14]=='4' && (p[19]=='8' || p[19]=='9' || p[19]=='a' || p[19]=='b') && p[36]=='\n';
}
static int ids(void){
    long b=open(boot,0),u=open(sys "uuid",0);
    check(b>=0 && u>=0 && read(b,data,7)==7 && read(b,data+7,40)==30 && !read(b,out,1));
    check(uuid(data) && pread(b,out,80,1)==36 && !memcmp(data+1,out,36));
    check(pread(u,out,80,0)==37 && uuid(out) && memcmp(data,out,37));
    check(pread(u,out+40,80,0)==37 && uuid(out+40) && memcmp(out,out+40,37));
    long pid=fork();
    if(!pid){
        check(pread(b,out,40,0)==37 && !memcmp(data,out,37));
        check(read(open(boot,0),out,37)==37 && !memcmp(data,out,37));
        return 0;
    }
    check(reap(pid));
    return 0;
}
static int params(void){
    const char *names[]={sys "poolsize",sys "entropy_avail",sys "write_wakeup_threshold",sys "urandom_min_reseed_secs"};
    for(int i=0;i<4;i++){
        long d=open(names[i],0);
        check(d>=0 && !call(80,d,st,0) && (st[2]&0777)==(i<2?0444:0644));
        check(pread(d,data,64,0)==(i==3?3:4) && !memcmp(data,i==3?"60\n":"256\n",i==3?3:4));
        check(read(d,out,1)==1 && read(d,out,64)==0);
    }
    return 0;
}
static int api(void){
    for(int f=0;f<9;f++){
        if(f>=6){check(get(data,1,f)==-22);continue;}
        check(get(data,4097,f)==4097 && memcmp(data,out,4097));
        check(get(out,4097,f)==4097 && memcmp(data,out,4097));
    }
    check(get(0,1,0)==-14 && get(0,0,0)==0);
    check(get(-1,0,0)==-14 && get(-1,0,6)==-22 && get(out,16,1UL<<32)==16);
    long size=(1<<20)+37;
    long big=six(222,0,size+1,3,34,-1,0);
    check(big>0 && get(big+1,size,0)==size && !call(215,big,size+1,0));
    long p=six(222,0,8192,3,34,-1,0);
    check(p>0 && !call(226,p+4096,4096,0));
    // ARM copy_to_user can stop at a short machine word before the fault.
    long got=get(p+3900,8192,0),n=read(open(random,0),p+4071,512);
    check(got>0 && got<=196 && n>0 && n<=25);
    got=get(p+3900,-1,0);
    check(got>0 && got<=196);
    return 0;
}
static int family(void){
    long d=open(urandom,2);
    check(d>=0 && write(d,"seed",4)==4);
    int f[2];
    check(!call(59,f,0,0));
    long child=fork();
    if(!child){
        closefd(f[0]);
        check(!later());
        check(read(d,data,256)==256 && write(f[1],data,256)==256);
        return 0;
    }
    closefd(f[1]);
    check(read(d,out,256)==256 && read(f[0],data,256)==256 && reap(child));
    check(memcmp(data,out,256));
    return 0;
}
static int denied(int guest){
    long d=open(random,2);
    check(d>=0);
    if(guest)check(!call(146,65534,65534,65534));
    check(call(175,0,0,0)!=0);
    check(ioctl(d,add,0)==-1 && ioctl(d,count,0)==-1 && ioctl(d,0x5206,0)==-1);
    check(ioctl(d,0x5204,0)==-1 && ioctl(d,0x5207,0)==-1);
    check(open(boot,2)==-13 && open(sys "write_wakeup_threshold",2)==-13);
    check(write(d,"seed",4)==4 && read(d,data,33)==33);
    return 0;
}
static int privileged(void){
    long d=open(urandom,2);
    int info[]={64,5,1,2},n=-1;
    check(d>=0 && !ioctl(d,add,info) && !ioctl(d,count,info));
    check(ioctl(d,add,0)==-14 && ioctl(d,count,0)==-14);
    info[0]=-1;
    check(ioctl(d,count,info)==-22 && ioctl(d,add,info)==-22);
    info[0]=0;info[1]=-1;
    check(ioctl(d,add,info)==-22);
    check(!ioctl(d,0x5204,0) && !ioctl(d,0x5206,0) && !ioctl(d,0x5207,0));
    check(!ioctl(d,entropy,&n) && n==256 && read(d,out,4096)==4096 && memcmp(out,data,4096));
    check(open(boot,2)==-13 && open(sys "uuid",2)==-13 && open(sys "entropy_avail",2)==-13);
    long t=open(sys "write_wakeup_threshold",2),s=open(sys "urandom_min_reseed_secs",2);
    check(t>=0 && s>=0 && write(t,"123\n",4)==4 && write(s,"2\n",2)==2);
    check(!params());
    check(!call(146,65534,65534,65534) && write(s,"1",1)==-13);
    return 0;
}
static int mounted(void){
    long b=open(boot,0);
    check(b>=0 && read(b,data,37)==37 && uuid(data));
    check(!six(40,"proc","/a","proc",0,0,0));
    check(read(open("/a/sys/kernel/random/boot_id",0),out,37)==37 && !memcmp(data,out,37));
    check(!six(40,"devtmpfs","/dev","devtmpfs",0,0,0));
    check(!io(0) && !io(1));
    long d=open(random,2);
    check(d>=0 && !six(40,0,"/dev",0,32|4,0,0));
    check(open(random,0)==-13 && open(urandom,0)==-13 && read(d,data,1)==1);
    return 0;
}
static int cold(char mode){
    long f=open("/tmp/input",mode=='w'?66:0);
    check(f>=0);
    if(mode=='w'){
        int info[]={32,8,1,2};
        long b=open(boot,0);
        check(read(b,data,37)==37 && write(f,data,37)==37);
        check(four(68,f,info,16,8184)==16);
        return 0;
    }
    if(mode=='b'){
        check(read(f,data,37)==37 && uuid(data));
        check(read(open(boot,0),out,37)==37 && uuid(out) && memcmp(data,out,37));
        return 0;
    }
    long p=six(222,0,12288,3,2,f,0),r=open(random,2);
    check(p>0 && r>=0);
    closefd(f);
    struct vector v[]={{(void *)(p+8184),8},{(void *)(p+8192),8}};
    if(mode=='i')check(call(66,r,v,2)==16);
    if(mode=='o')check(call(65,r,v,2)==16);
    if(mode=='j')check(!ioctl(r,add,p+8184));
    if(mode=='d')check(!call(146,65534,65534,65534) && ioctl(r,add,p+8184)==-1);
    return 0;
}
int main(int argc,char **argv){
    check(argc==2);
    switch(argv[1][0]){
        case 'r':return io(0);
        case 'u':return io(1);
        case 'v':return vectors();
        case 'e':return poll_devices();
        case 'a':return api();
        case 'l':return ids();
        case 'p':return params();
        case 'f':return family();
        case 'n':return denied(0);
        case 'g':return denied(1);
        case 'm':return mounted();
        case 'c':return privileged();
        case 'w':case 'i':case 'o':case 'j':case 'd':case 'b':return cold(argv[1][0]);
        default:return 252;
    }
}
