// SPDX-License-Identifier: GPL-3.0-or-later
#include "arm_probe.h"

#define cwd -100
#define pathonly 0x200000
#define openat(fd,p,f) call(56,fd,p,f)
#define open(p,f) openat(cwd,p,f)
#define mount(s,t,k,f,d) six(40,s,t,k,f,d,0)
#define unmount(t,f) call(39,t,f,0)
#define sys(t) mount("sysfs",t,"sysfs",14,"")
#define dev(t) mount("devtmpfs",t,"devtmpfs",2|(1<<24),"mode=0755,size=4m")
#define sx(fd,p,x) six(291,fd,p,0x1000,0x1000,x,0)
#define cpu "/sys/devices/system/cpu"
static word a[32],b[32],fs[15];
static char buf[512];
static int views(void){
    long old=open("/sys",pathonly);
    check(old==3 && !sys("/proc/self/fd/3"));
    check(open("/sys/old",0)==-2 && openat(old,"old",0)>=0);
    check(!call(43,"/sys",fs,0) && fs[0]==0x62656572 && fs[10]==(32|4096|14));
    check(!sx(cwd,"/sys",a) && !sx(old,"",b) && a[18]!=b[18] && (a[1]&0x2000));
    check(!sx(cwd,cpu "/online",b) && b[18]==a[18] && !(b[1]&0x2000));
    long fd=open(cpu "/online",0);
    check(fd>=0 && call(63,fd,buf,8)==2 && buf[0]=='0' && buf[1]=='\n');
    check(unmount("/sys",0)==-16);
    closefd(fd);
    check(!unmount("/sys",0) && open("/sys/old",0)>=0);
    return 0;
}
static int console(void){
    check(!dev("/dev"));
    long fd=open("/dev/console",2);
    check(fd>=0 && call(62,fd,0,0)==-29 && call(63,fd,buf,1)==0);
    check(call(64,fd,"boot",4)==4 && unmount("/dev",0)==-16);
    closefd(fd);
    check(!unmount("/dev",0));
    return 0;
}
static int device(void){
    check(!dev("/dev") && !call(43,"/dev",fs,0) && fs[0]==0x01021994 && fs[2]==1024 && fs[10]==34);
    long fd=open("/dev/null",2);
    check(fd>=0 && call(64,fd,"abc",3)==3 && call(63,fd,buf,8)==0);
    check(!mount(0,"/dev",0,32|4,0) && !call(44,fd,fs,0) && fs[10]==36);
    check(open("/dev/null",0)==-13 && call(64,fd,"abc",3)==3);
    long path=open("/dev/null",pathonly);
    check(path>=0 && !unmount("/dev",2));
    check(!call(44,path,fs,0) && fs[0]==0x01021994 && open("/dev/null",0)>=0);
    return 0;
}
static int bind_view(void){
    check(!sys("/sys") && !mount(cpu,"/mnt",0,4096,0));
    check(!sx(cwd,cpu,a) && !sx(cwd,"/mnt",b) && a[4]==b[4] && a[17]==b[17]);
    check(a[18]!=b[18] && (b[1]&0x2000) && !(a[1]&0x2000));
    check(!mount(0,"/mnt",0,32|4096|1,0) && !call(43,"/mnt",fs,0) && fs[10]==(33|4096));
    check(!call(43,"/sys",fs,0) && fs[10]==(32|4096|14));
    check(!unmount("/sys",0) && !call(49,"/mnt/cpu0",0,0));
    check(call(17,buf,sizeof(buf),0)==10 && buf[5]=='c' && buf[8]=='0');
    check(unmount("/mnt",0)==-16 && !call(49,"../..",0,0) && call(17,buf,8,0)==2);
    check(!unmount("/mnt",0));
    return 0;
}
static int nested(void){
    check(!sys("/sys") && !dev("/sys/class") && unmount("/sys",0)==-16);
    long fd=open("/sys",0);
    check(fd>=0 && call(61,fd,buf,sizeof(buf))>0 && !call(61,fd,buf,sizeof(buf)));
    check(!call(49,"/sys/class",0,0) && !unmount("/sys",2));
    check(open("/sys/class/null",0)==-2 && openat(fd,"class/null",2)>=0);
    check(!call(49,"..",0,0) && !call(49,"..",0,0));
    check(call(17,buf,sizeof(buf),0)==-2 && open("class/null",0)>=0);
    return 0;
}
static int stack(void){
    check(!sys("/sys") && !dev("/sys") && open(cpu,0)==-2);
    check(!call(43,"/sys",fs,0) && fs[0]==0x01021994);
    check(!unmount("/sys",0) && !sx(cwd,cpu,a));
    check(!unmount("/sys",0) && open("/sys/old",0)>=0);
    return 0;
}
static int proc(void){
    check(!sys("/sys") && !mount("proc","/mnt","proc",14,0));
    long fd=open("/sys",pathonly);
    long info=open("/mnt/self/fdinfo/3",0);
    check(fd==3 && info>=0 && call(63,info,buf,sizeof(buf))>0);
    check(!sx(fd,"",a));
    word m=0;
    for(unsigned i=0;i+10<sizeof(buf);i++){
        if(buf[i]=='m' && buf[i+1]=='n' && buf[i+2]=='t'){
            for(i+=8;buf[i]>='0' && buf[i]<='9';i++)m=10*m+buf[i]-'0';
            break;
        }
    }
    check(four(78,cwd,"/mnt/self/fd/3",buf,8)==4 && buf[0]=='/' && buf[3]=='s');
    long link=open("/mnt/self/fd/3",pathonly|0x8000);
    check(link>=0 && four(78,link,"",buf,2)==2 && buf[1]=='s');
    check(!sx(link,"",b) && ((b[3]>>32)&0170000)==0120000);
    closefd(link);
    check(m==a[18] && !sx(cwd,"/mnt/self/fd/3",b) && b[18]==m);
    check(!sx(info,"",a) && !sx(cwd,"/mnt",b) && a[18]==b[18]);
    check(unmount("/mnt",0)==-16 && !unmount("/mnt",2));
    check(!call(44,info,fs,0) && fs[0]==0x9fa0);
    return 0;
}
static int errors(void){
    check(sys(-1)==-14 && sys("/missing")==-2 && sys("/sys/old")==-20);
    check(mount(0,"/mnt","unknown",0,0)==-19 && unmount("/mnt",0)==-22);
    check(mount(0,"/mnt","devtmpfs",0,"size=q")==-22);
    check(mount(0,"/mnt","sysfs",0,-1)==-14 && sys("/proc/self/fd/99")==-2);
    check(!sys("/sys") && unmount("/sys",4)==-22 && unmount(cpu,0)==-22);
    check(!call(146,1000,0,0) && sys("/mnt")==-1 && unmount("/sys",2)==-1);
    return 0;
}
static int limits(void){
    word last=0;
    for(int i=0;i<32;i++){
        check(!sys("/sys") && !sx(cwd,"/sys",a) && a[18]>last);
        last=a[18];
    }
    check(sys("/sys")==-28);
    for(int i=0;i<32;i++)check(!unmount("/sys",0));
    for(int i=0;i<40;i++){
        check(!sys("/sys") && !sx(cwd,"/sys",a) && a[18]>last);
        last=a[18];
        check(!unmount("/sys",2));
    }
    return 0;
}
static int inherit(void){
    check(!sys("/sys"));
    long fd=open(cpu "/online",0);
    check(fd>=0);
    long pid=six(220,17,0,0,0,0,0);
    if(!pid){
        check(unmount("/sys",0)==-16 && !unmount("/sys",2));
        return 0;
    }
    check(!later() && reap(pid) && open(cpu,0)==-2 && call(63,fd,buf,2)==2);
    return 0;
}
static int writable(void){
    check(!call(34,cwd,"/tmp/m",0755) && !sys("/tmp/m"));
    check(call(35,cwd,"/tmp/m",0x200)==-16 && four(38,cwd,"/tmp/m",cwd,"/tmp/q")==-16);
    check(!call(34,cwd,"/tmp/q",0755) && four(38,cwd,"/tmp/q",cwd,"/tmp/m")==-16);
    check(open("/tmp/m/devices/system/cpu/possible",0)>=0 && !unmount("/tmp/m",2));
    check(!call(35,cwd,"/tmp/m",0x200));
    return 0;
}
static int uts(void){
    check(!call(160,buf,0,0) && buf[65]=='t' && buf[325]=='(');
    check(call(170,-1,65,0)==-22 && call(171,-1,-1,0)==-22);
    check(!call(170,"guest",0x100000005UL,0));
    check(!call(171,"domain",6,0) && call(170,-1,2,0)==-14);
    check(!call(160,buf,0,0) && buf[65]=='g' && !buf[70] && buf[325]=='d');
    for(int i=0;i<64;i++)buf[i]='z';
    check(!call(170,buf,64,0) && !call(160,buf,0,0) && buf[128]=='z' && !buf[129]);
    check(!call(171,0,0,0) && !call(160,buf,0,0) && !buf[325]);
    long pid=six(220,17,0,0,0,0,0);
    if(!pid){
        check(!call(170,"child",5,0));
        return 0;
    }
    check(reap(pid) && !call(160,buf,0,0) && buf[65]=='c' && !buf[70]);
    check(!call(146,1000,0,0) && call(170,-1,65,0)==-1 && call(171,0,0,0)==-1);
    check(!call(160,buf,0,0) && buf[65]=='c' && !buf[325]);
    return 0;
}
int main(int argc,char **argv){
    check(argc==2);
    switch(argv[1][0]){
        case 'c':return console();
        case 'u':return uts();
        case 'v':return views();
        case 'd':return device();
        case 'b':return bind_view();
        case 'n':return nested();
        case 's':return stack();
        case 'p':return proc();
        case 'e':return errors();
        case 'l':return limits();
        case 'f':return inherit();
        case 'w':return writable();
    }
    return 240;
}
