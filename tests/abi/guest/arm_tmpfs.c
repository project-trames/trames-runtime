// SPDX-License-Identifier: GPL-3.0-or-later
#include "arm_probe.h"

#define cwd -100
#define open(p,f) four(56,cwd,p,f,0644)
#define fresh 0xc2
#define mkdir(p) call(34,cwd,p,0755)
#define put(f,b,n) call(64,f,b,n)
#define get(f,b,n,o) four(67,f,b,n,o)
#define stat(f,a) call(80,f,a,0)
#define link(p,q) six(37,cwd,p,cwd,q,0,0)
#define rename(p,q) four(38,cwd,p,cwd,q)
#define unlink(p) call(35,cwd,p,0)
#define mount(p,f,d) six(40,"tmpfs",p,"tmpfs",f,d,0)
#define unmount(p,f) call(39,p,f,0)
#define cap(p) call(43,p,fs,0)
static word fs[15],a[16],b[16];
static char buf[20000];
static int sparse(void){
    long fd=open("sparse",fresh|0x1000);
    check(fd>=0 && !call(46,fd,1UL<<32,0) && !stat(fd,a) && !a[8]);
    check(get(fd,buf,3,0x100000000UL-4)==3 && !buf[0]);
    check(four(68,fd,"abcd",4,4094)==4 && get(fd,buf,6,4093)==6);
    check(!buf[0] && buf[1]=='a' && buf[4]=='d' && !buf[5]);
    check(!call(46,fd,4095,0) && !call(46,fd,8192,0));
    check(get(fd,buf,4,4094)==4 && buf[0]=='a' && !buf[1] && !buf[2] && !buf[3]);
    check(!call(82,fd,0,0) && !call(83,fd,0,0));
    return 0;
}
static int aliases(void){
    long fd=open("a",fresh);
    check(fd>=0 && put(fd,"old",3)==3 && !link("a","b"));
    long other=open("b",2|0x400);
    check(other>=0 && put(other,"!",1)==1 && !stat(fd,a) && !stat(other,b));
    check(a[1]==b[1] && (a[2]>>32)==2 && a[6]==4);
    check(!unlink("a") && !rename("b","c") && !unlink("c"));
    check(!stat(other,b) && !(b[2]>>32) && get(fd,buf,4,0)==4 && buf[3]=='!');
    long freshfd=open("c",fresh);
    check(freshfd>=0 && !stat(freshfd,b) && b[1]!=a[1] && !b[6]);
    return 0;
}
static int mapped(void){
    long fd=open("map",fresh);
    check(fd>=0 && !call(46,fd,12288,0));
    long rd=open("map",0);
    check(rd>=0);
    volatile char *p=(void *)six(222,0,12288,1,1,rd,0);
    check((long)p>0 && !p[4096] && !p[8193]);
    check(four(68,fd,"xyz",3,8191)==3 && p[8191]=='x' && p[8193]=='z');
    check(!call(46,fd,8192,0) && !call(46,fd,12288,0) && !p[8193]);
    check(!unlink("map") && four(68,fd,"x",1,2)==1 && p[2]=='x');
    closefd(fd);closefd(rd);
    check(p[2]=='x' && !call(215,p,12288,0));
    return 0;
}
static int live(void){
    long fd=open("live",fresh);
    check(fd>=0 && put(fd,"abcd",4)==4 && !call(46,fd,8192,0) && !link("live","other"));
    long rd=open("other",0);
    check(rd>=0);
    volatile char *ro=(void *)six(222,0,8192,1,1,rd,0);
    volatile char *cow=(void *)six(222,0,8192,3,2,fd,0);
    check((long)ro>0 && (long)cow>0 && ro[1]=='b' && cow[2]=='c');
    check(call(226,ro,4096,3)==-13);
    volatile char *p=(void *)six(222,0,8192,3,1,fd,0);
    volatile char *q=(void *)six(222,0,4096,1,1,fd,4096);
    check((long)p>0 && (long)q>0 && p[2]=='c' && !q[10]);
    p[1]='Y';p[4106]='Z';
    check(ro[1]=='Y' && q[10]=='Z' && get(rd,buf,4,0)==4 && buf[1]=='Y');
    cow[1]='P';
    check(!call(226,q,4096,3));
    q[10]='Q';
    check(p[4106]=='Q' && four(68,fd,"W",1,1)==1 && p[1]=='W' && cow[1]=='P');
    check(get(fd,p+4096,4,0)==4 && q[1]=='W');
    long pid=six(220,17,0,0,0,0,0);
    if(!pid){
        check(q[1]=='W' && p[1]=='W');
        p[1]='F';
        return 0;
    }
    check(reap(pid) && p[1]=='F' && ro[1]=='F' && cow[1]=='P');
    check(!call(215,p,8192,0) && !call(215,q,4096,0));
    check(!call(215,cow,8192,0) && !call(215,ro,8192,0));
    check(get(rd,buf,4,0)==4 && buf[1]=='F');
    p=(void *)six(222,0,8192,3,1,fd,0);
    check((long)p>0 && p[4106]=='Q' && !call(46,fd,2,0) && !call(46,fd,8192,0));
    check(p[1]=='F' && !p[2] && !p[4106]);
    p[4106]='R';
    check(get(rd,buf,1,4106)==1 && buf[0]=='R');
    closefd(fd);closefd(rd);
    check(!unlink("live") && !unlink("other") && p[1]=='F');
    return 0;
}
static int reservations(void){
    check(!mount("/run",0,"size=4k"));
    long fd=open("/run/shared",fresh);
    check(fd>=0 && !call(46,fd,8192,0));
    check(six(222,0,8192,3,1,fd,0)==-28 && !cap("/run") && fs[3]==1);
    volatile char *p=(void *)six(222,0,4096,3,1,fd,0);
    check((long)p>0 && !cap("/run") && !fs[3]);
    check(mount("/run",32|1,0)==-16);
    check(!call(46,fd,2,0));
    p[300]='X';
    check(!call(46,fd,4096,0) && !p[300]);
    p[0]='A';
    check(put(fd,"X",1)==1 && p[0]=='X' && !stat(fd,a) && a[8]==8);
    check(!call(46,fd,0,0) && !cap("/run") && fs[3]==1);
    check(!call(46,fd,4096,0) && !p[0] && !cap("/run") && !fs[3]);
    check(!unlink("/run/shared"));
    closefd(fd);
    check(!call(226,p,4096,1) && mount("/run",32|1,0)==-16);
    check(unmount("/run",0)==-16 && !call(215,p,4096,0));
    check(!mount("/run",32|1,0));
    check(!cap("/run") && fs[3]==1 && !unmount("/run",0));
    return 0;
}
static int share(void){
    long fd=open("fork",fresh);
    check(fd>=0);
    long pid=six(220,17,0,0,0,0,0);
    if(!pid){
        check(put(fd,"one",3)==3 && !rename("fork","shared"));
        return 0;
    }
    check(!later() && reap(pid) && put(fd,"two",3)==3);
    long rd=open("shared",0);
    check(rd>=0 && get(rd,buf,6,0)==6 && buf[0]=='o' && buf[3]=='t');
    return 0;
}
static int large(void){
    check(!mount("/run",0,"nr_inodes=4102"));
    char path[]="/run/f0000";
    for(int i=0;i<4100;i++){
        for(int j=9,n=i;j>=6;j--,n/=10) path[j]='0'+n%10;
        check(!mkdir(path));
    }
    check(!cap("/run") && fs[6]==1);
    long fd=open("/run",0x404002);
    check(fd>=0 && !cap("/run") && !fs[6] && mkdir("/run/end")==-28);
    closefd(fd);
    check(!mkdir("/run/end") && !cap("/run") && !fs[6]);
    return 0;
}
static int defaults(void){
    check(!mount("/run",0,0));
    check(!cap("/run") && fs[2]>4096 && fs[2]==fs[5] && fs[6]+1==fs[5]);
    word blocks=fs[2];
    check(!mount("/run",32,"nr_inodes=0") && !cap("/run"));
    check(fs[2]==blocks && !fs[5] && !fs[6]);
    check(mount("/run",32,"nr_inodes=100")==-22);
    check(!mount("/run",32,"size=0") && !cap("/run") && !fs[2] && !fs[3]);
    check(mount("/run",32,"size=16m")==-22);
    return 0;
}
static int quota(void){
    check(!mount("/run",2,"size=8k,nr_inodes=3,mode=0755"));
    check(!cap("/run") && fs[2]==2 && fs[3]==2 && fs[5]==3 && fs[6]==2);
    long fd=open("/run/a",fresh);
    check(fd>=0 && put(fd,buf,sizeof(buf))==8192 && put(fd,buf,1)==-28);
    check(mount("/run",32|1,"size=4k")==-16);
    check(mount("/run",32,"size=4k")==-22 && !cap("/run") && fs[2]==2 && !fs[3]);
    check(!mount("/run",32|4096,"size=4k") && !cap("/run") && fs[2]==2);
    check(!link("/run/a","/run/b") && !mkdir("/run/dir") && mkdir("/run/q")==-28);
    check(!cap("/run") && !fs[3] && !fs[6]);
    check(!unlink("/run/b") && !unlink("/run/a") && !cap("/run") && !fs[3]);
    check(!call(46,fd,17,0) && !cap("/run") && fs[3]==1);
    check(!stat(fd,a) && a[8]==8);
    closefd(fd);
    check(!cap("/run") && fs[3]==2 && fs[6]==1 && !mkdir("/run/now"));
    return 0;
}
static int policy(void){
    check(mount("/run",0,"mode=888")==-22 && mount("/run",0,"size=1q")==-22);
    check(!mount("/run",8,"mode=01777,uid=31,gid=42,size=20%,nr_inodes=800k"));
    word info[14];
    check(!call(179,info,0,0) && info[4] && (unsigned)info[13]==1);
    check(!cap("/run") && fs[2]==(info[4]/5+4095)/4096);
    check(!mount("/run",32|8,"size=25%") && !cap("/run") && fs[2]==(info[4]/4+4095)/4096);
    long dir=open("/run",0);
    check(dir>=0 && !stat(dir,a) && (a[2]&07777)==01777 && (unsigned)a[3]==31 && (a[3]>>32)==42);
    long fd=open("/run/exec",fresh);
    check(fd>=0 && !call(52,fd,0777,0) && call(48,cwd,"/run/exec",1)==-13);
    check(!call(46,fd,4096,0) && six(222,0,4096,5,2,fd,0)==-1);
    long nx=six(222,0,4096,1,2,fd,0);
    check(nx>0 && call(226,nx,4096,5)==-13);
    check(!call(36,"exec",cwd,"/run/ln"));
    check(mount("/run",32|1|256,0)==-16 && put(fd,"x",1)==1);
    check(!call(215,nx,4096,0));
    closefd(fd);
    fd=open("/run/exec",0);
    check(fd>=0 && !mount("/run",32|1|256,0) && open("/run/ln",0)==-40);
    check(six(222,0,4096,3,1,fd,0)==-13);
    long ro=six(222,0,4096,1,1,fd,0);
    check(ro>0 && call(226,ro,4096,3)==-13);
    check(open("/run/exec",2)==-30 && put(fd,"x",1)==-9 && mkdir("/run/test")==-30);
    check(unlink("/run/exec")==-30 && call(52,fd,0,0)==-30 && call(45,"/run/exec",0,0)==-30);
    check(!mount("/run",32,0) && put(open("/run/exec",2),"x",1)==1 && open("/run/ln",0)>=0);
    return 0;
}
static int nested(void){
    check(!six(40,"devtmpfs","/dev","devtmpfs",2,"mode=755,size=4m",0));
    check(!mkdir("/dev/shm") && !mkdir("/dev/pts") && !mount("/dev/shm",6,"mode=1777"));
    check(!mount("/run",2,"mode=755") && !mkdir("/run/systemd"));
    long fd=open("/dev/shm/part",fresh);
    check(fd>=0 && put(fd,"data",4)==4 && !stat(fd,a));
    check(link("/dev/shm/part","/run/cross")==-18 && rename("/dev/shm/part","/run/cross")==-18);
    check(rename("/dev/shm","/dev/old")==-16 && unmount("/dev",0)==-16);
    check(!unmount("/dev",2) && open("/dev/shm/part",0)==-2 && get(fd,buf,4,0)==4);
    check(!mount("/tmp",0,0));
    long next=open("/tmp/b",fresh);
    check(next>=0 && !stat(next,b) && a[0]!=b[0] && a[1]!=b[1]);
    check(!call(44,fd,fs,0) && fs[0]==0x01021994);
    return 0;
}
static int provider(void){
    check(!mount("/run",0,0));
    long fd=open("/run/p",fresh);
    check(fd>=0 && put(fd,buf,sizeof(buf))==sizeof(buf));
    check(!call(267,fd,0,0) && !call(83,fd,0,0) && !call(82,fd,0,0));
    check(!cap("/run") && !call(44,fd,fs,0) && get(fd,buf,sizeof(buf),0)==sizeof(buf));
    check(!mkdir("/run/dir") && !rename("/run/p","/run/dir/alias"));
    closefd(fd);
    check(!unmount("/run",0));
    return 0;
}
static int launch(char **env){
    long src=open("/bin/true",0),dst=open("/tmp/app",fresh);
    check(src>=0 && dst>=0);
    for(;;){
        long count=call(63,src,buf,sizeof(buf));
        check(count>=0);
        if(!count) break;
        check(put(dst,buf,count)==count);
    }
    check(!call(52,dst,0755,0));
    closefd(src);closefd(dst);
    char *args[]={"/tmp/app",0};
    call(221,args[0],args,env);
    return 242;
}
int main(int argc,char **argv,char **env){
    check(argc>=2);
    switch(argv[1][0]){
        case 'r':return reservations();
        case 'd':return defaults();
        case 'l':return large();
        case 'q':return quota();
        case 'n':return nested();
        case 'p':return policy();
        case 'z':return provider();
        case 'g':
            check(argc>=3 && !mount("/tmp",0,"size=16m"));
            if(argv[2][0]=='e') return launch(env);
            if(argv[2][0]=='/') {
                call(221,argv[2],argv+2,env);
                return 241;
            }
            check(!call(49,"/tmp",0,0));
            argv++;
            break;
    }
    switch(argv[1][0]){
        case 'l':return live();
        case 's':return sparse();
        case 'a':return aliases();
        case 'm':return mapped();
        case 'f':return share();
    }
    return 240;
}
