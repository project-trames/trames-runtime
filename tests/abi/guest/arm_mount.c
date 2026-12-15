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
static int sample(int fd, short events){
    struct duration zero={0};
    struct pollfd p={fd,events,0};
    long r=six(73,&p,1,&zero,0,8,0);
    return r==(p.ready!=0)?p.ready:-1;
}
static int topology(void){
    int fd=open("/proc/self/mountinfo",0),other=open("/proc/1/mounts",0);
    int copy=call(23,fd,0,0),ep=call(20,0,0,0),parent=call(20,0,0,0);
    struct event e={0x80000002,42},out={0},readable={1,24};
    check(fd>=0 && other>=0 && copy>=0 && ep>=0 && parent>=0);
    check(ctl(ep,1,open("/proc/self/stat",0),&e)==-1);
    check(ctl(ep,1,open("/proc/self/mountinfo",pathonly),&e)<0);
    check(!ctl(ep,1,fd,&e) && !ctl(parent,1,ep,&readable));
    check(sample(copy,67)==65 && sample(other,2)==0);
    check(sys("/absent")==-2 && !wait(parent,&out,1,0));
    check(!sys("/sys") && wait(parent,&out,1,0)==1 && out.data==24);
    check(wait(ep,1,1,0)==-14 && wait(parent,&out,1,0)==1);
    check(wait(ep,&out,1,0)==1 && out.data==42 && out.mask==10);
    check(sample(copy,2)==0 && sample(other,2)==10 && sample(other,2)==0);
    check(!mount(0,"/sys",0,33,0) && wait(ep,&out,1,0)==1 && out.mask==10);
    check(!mount("/sys","/mnt",0,8192,0) && sample(copy,0)==8);
    check(!wait(ep,&out,1,0) && !unmount("/mnt",0));
    check(sample(copy,67)==75 && !wait(parent,&out,1,0));
    long child=call(220,17,0,0);
    if(!child){
        check(!later() && !sys("/sys"));
        return 0;
    }
    check(child>0 && wait(ep,&out,1,500)==1 && out.mask==10 && reap(child));
    check(!wait(ep,&out,1,0));
    return 0;
}
static int modern(void){
    int fd=open("/proc/self/mounts",0);
    int c=call(430,"tmpfs",0,0);
    check(fd>=0 && c>=0 && !six(431,c,6,0,0,0,0));
    int t=call(432,c,0,0);
    check(t>=0 && !call(34,t,"child",0755));
    word attr[]={2,0,0,0};
    check(!six(442,t,"",0x1000,attr,32,0) && sample(fd,2)==0);
    c=call(430,"tmpfs",0,0);
    check(c>=0 && !six(431,c,6,0,0,0,0));
    int sub=call(432,c,0,0);
    check(sub>=0 && !six(429,sub,"",t,"child",4,0) && sample(fd,2)==0);
    check(!six(429,t,"",cwd,"/mnt",4,0) && sample(fd,2)==10);
    check(!six(442,sub,"",0x1000,attr,32,0) && sample(fd,2)==10);
    int pick=call(433,cwd,"/mnt",0);
    check(pick>=0 && !six(431,pick,1,"size","16k",0,0));
    check(!six(431,pick,7,0,0,0,0) && sample(fd,2)==10 && sample(fd,2)==0);
    return 0;
}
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
    int quota=open("/proc/sys/fs/mount-max",2);
    check(quota>=0 && call(63,quota,buf,10)==7 && buf[0]=='1' && buf[5]=='0');
    check(call(62,quota,0,0)==0 && call(64,quota,"0",1)==-22);
    // The implicit root and proc consume two attachments.
    check(call(64,quota,"1026",4)==4);
    for(int i=0;i<1024;i++){
        check(!sys("/sys") && !sx(cwd,"/sys",a) && a[18]>last);
        last=a[18];
    }
    check(sys("/sys")==-28);
    int detached=call(428,cwd,"/sys",1);
    check(detached>=0 && six(429,detached,"",cwd,"/mnt",4,0)==-28);
    check(call(62,quota,0,0)==0 && call(64,quota,"1027",4)==4);
    check(!six(429,detached,"",cwd,"/mnt",4,0));
    closefd(detached);
    check(!unmount("/mnt",0));
    for(int i=0;i<1024;i++)check(!unmount("/sys",0));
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
extern char *strstr(const char *,const char *);
extern int strcmp(const char *,const char *);
extern int snprintf(char *,word,const char *,...);
static char table[8192],other[8192];
static int snapshot(int fd,char *out,int start){
    while(start<8191){
        long n=call(63,fd,out+start,37);
        if(n<0)return 0;
        if(!n){
            out[start]=0;
            return start;
        }
        start+=n;
    }
    return 0;
}
static int listing(const char *path,char *out){
    int fd=open(path,0);
    if(fd<0)return 0;
    int n=snapshot(fd,out,0);
    return !call(57,fd,0,0) && n;
}
static int report(void){
    int fd=open("/proc/self/mountinfo",0);
    check(fd>=0 && call(63,fd,table,11)==11);
    check(!sys("/sys") && !dev("/sys/class"));
    check(snapshot(fd,table,11) && !strstr(table," /sys "));
    check(!call(62,fd,0,0) && snapshot(fd,table,0));
    check(!sx(cwd,"/sys",a) && !sx(cwd,"/sys/class",b));
    snprintf(buf,sizeof(buf),"%lu %lu 0:13 / /sys/class rw,nosuid - devtmpfs",b[18],a[18]);
    check(strstr(table,buf) && strstr(table," /sys rw,nosuid,nodev,noexec,relatime - sysfs"));
    check(listing("/proc/1/mountinfo",other) && !strcmp(table,other));
    check(!mount(cpu,"/mnt",0,4096,0) && !mount(0,"/mnt",0,32|4096|1,0));
    check(!mount(0,"/mnt",0,1<<20,0));
    check(listing("/proc/self/mountinfo",table));
    check(strstr(table," /devices/system/cpu /mnt ro,relatime shared:"));
    check(listing("/proc/mounts",table) && listing("/proc/1/mounts",other) && !strcmp(table,other));
    check(strstr(table,"sysfs /mnt sysfs ro,relatime 0 0\n"));
    int pinned=open("/sys/class",pathonly);
    check(pinned>=0 && unmount("/sys",1)==-16 && !unmount("/sys",2));
    check(listing("/proc/self/mountinfo",table) && !strstr(table," /sys") && strstr(table," /mnt "));
    check(!unmount("/mnt",1) && !mount("proc","/mnt","proc",14,0));
    check(listing("/mnt/self/mountinfo",table) && listing("/mnt/1/mountinfo",other) && !strcmp(table,other));
    check(strstr(table," /mnt rw,nosuid,nodev,noexec,relatime - proc "));
    check(listing("/mnt/mounts",table) && strstr(table,"proc /mnt proc "));
    return 0;
}
static int escaping(void){
    const char *dir="/mnt/path a\tb\nc\\d";
    check(!mount("tmpfs","/mnt","tmpfs",0,0) && !call(34,cwd,dir,0755));
    check(!mount(dir,"/sys",0,4096,0) && !sys(dir));
    check(listing("/proc/self/mountinfo",table));
    check(strstr(table," /path\\040a\\011b\\012c\\134d /sys "));
    check(strstr(table," / /mnt/path\\040a\\011b\\012c\\134d "));
    check(!unmount(dir,0) && !unmount("/sys",0) && !unmount("/mnt",0));
    return 0;
}
static int disk(void){
    const char *file="/tmp/stored";
    int fd=four(56,cwd,file,0x42,0600);
    check(fd>=0 && call(64,fd,"ok",2)==2 && mount(0,"/tmp",0,33,0)==-16);
    check(unmount("/tmp",1)==-16);
    closefd(fd);
    fd=open(file,0);
    check(fd>=0 && !mount(0,"/tmp",0,33,0));
    check(!call(44,fd,fs,0) && fs[10]==35 && call(63,fd,buf,2)==2);
    check(open(file,2)==-30 && call(45,file,0,0)==-30 && call(35,cwd,file,0)==-30);
    check(call(34,cwd,"/tmp/no",0755)==-30 && unmount("/tmp",0)==-16);
    check(listing("/proc/self/mountinfo",table) && strstr(table,"2 1 0:2 / /tmp ro,nosuid - trames trames ro\n"));
    closefd(fd);
    check(!mount(0,"/tmp",0,32,0) && !call(34,cwd,"/tmp/m",0755));
    check(!sys("/tmp/m") && unmount("/tmp",0)==-16 && !unmount("/tmp/m",0));
    check(!call(49,"/tmp",0,0) && unmount("/tmp",0)==-16 && !call(49,"/",0,0));
    int watch=call(26,NB,0,0);
    int wd=call(27,watch,file,2);
    check(wd>0 && !unmount("/tmp",1));
    unsigned events[8];
    check(call(63,watch,events,sizeof(events))==32);
    check(events[0]==(unsigned)wd && events[1]==0x2000 && events[4]==events[0] && events[5]==0x8000);
    check(open(file,0)==-2 && !sx(cwd,"/tmp",a) && a[18]==1 && unmount("/tmp",0)==-22);
    check(listing("/proc/self/mountinfo",table) && !strstr(table," /tmp "));
    return 0;
}

// The delayed store completes SYNC_VOLUME after the child has opened
// the cached path. Publishing the update from the initial checks alone
// would strand a writer or invalidate the child's live description.
static int racing(int detach){
    int p[2];
    int events=open("/proc/self/mountinfo",0);
    check(events>=0);
    int fd=four(56,cwd,"/tmp/cached",0x42,0600);
    check(fd>=0 && !call(59,p,0,0));
    closefd(fd);
    long child=call(220,17,0,0);
    if(!child){
        check(!later());
        fd=open("/tmp/cached",detach?0:2);
        check(fd>=0 && call(63,p[0],buf,1)==1 && !sx(fd,"",a) && a[18]==2);
        if(!detach)check(call(64,fd,"X",1)==1);
        return 0;
    }
    check(child>0);
    long result=detach?unmount("/tmp",1):mount(0,"/tmp",0,33,0);
    check(result==-16 && call(64,p[1],"y",1)==1 && reap(child));
    check(!call(43,"/tmp",fs,0) && fs[10]==34);
    check(sample(events,2)==0 && !unmount("/tmp",1) && sample(events,2)==10);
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
        case 't':return topology();
        case 'm':return modern();
        case 'r':return report();
        case 'a':return escaping();
        case 'g':return disk();
        case 'h':return racing(0);
        case 'i':return racing(1);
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
