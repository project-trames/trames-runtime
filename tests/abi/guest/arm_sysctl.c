// SPDX-License-Identifier: GPL-3.0-or-later
// Only the read-only cases in arm_sysctl.py run on native Linux.
#include "arm_probe.h"
#define open(p,f) call(56,-100,p,f)
#define get(fd,p,n) four(67,fd,p,n,0)
#define put(fd,s) four(68,fd,s,sizeof(s)-1,0)
#define nr "/proc/sys/fs/nr_open"
#define count "/proc/sys/fs/file-nr"
#define maximum "/proc/sys/fs/file-max"
#define threads "/proc/sys/kernel/threads-max"
#define pids "/proc/sys/kernel/pid_max"
#define cap "/proc/sys/kernel/cap_last_cap"
#define dgrams "/proc/sys/net/unix/max_dgram_qlen"
#define quota "/proc/sys/kernel/keys/root_maxkeys"
static char buf[128];
static long number(long fd){
    long n=get(fd,buf,sizeof buf);
    if(n<2)return -1;
    word v=0;
    for(long i=0;i<n;i++){
        if(buf[i]=='\n'||buf[i]=='\t')return v;
        if(buf[i]<'0'||buf[i]>'9')return -1;
        v=v*10+buf[i]-'0';
    }
    return -1;
}
static int basics(void){
    const char *paths[]={nr,count,maximum,threads,pids,cap,dgrams,quota,
                         "/proc/sys/kernel/keys/maxkeys","/proc/sys/kernel/keys/root_maxbytes",
                         "/proc/sys/kernel/keys/maxbytes"};
    for(word i=0;i<sizeof paths/sizeof paths[0];i++){
        long fd=open(paths[i],0);
        word fs[16],st[16];
        check(fd>=0 && !call(44,fd,fs,0) && fs[0]==0x9fa0);
        check(!call(80,fd,st,0) && (st[2]&0170777)==(word)(i==1||i==5?0100444:0100644));
        check(number(fd)>0);
        check(call(63,fd,buf,1)==1 && call(63,fd,buf,sizeof buf)==0);
        check(call(62,fd,0,0)==0 && call(63,fd,buf,sizeof buf)>1);
        check(call(64,fd,"0",1)==-9);
        closefd(fd);
    }
    return 0;
}
static int readonly(void){
    long fd=open(cap,0);
    check(fd>=0 && number(fd)==40);
    check(get(fd,1,8)==-14 && four(67,fd,1,8,1)==0);
    check(open("/proc/sys/no-such-entry",0)==-2);
    check(call(48,-100,cap,2)==-13 && open(cap,2)==-13);
    check(open(count,1)==-13);
    check(call(48,-100,nr,3)==-13);
    return 0;
}
static int numeric(void){
    long fd=open(nr,2|512);
    check(fd>=0 && number(fd)==1048576);
    check(put(fd,"0x80000\n")==8 && number(fd)==524288);
    check(call(64,fd,"0100 \txyz",9)==6 && number(fd)==64);
    check(call(64,fd,"bad",3)==3 && number(fd)==64);
    check(call(62,fd,0,1)==9);
    check(put(fd,"+100")==-22 && put(fd,"63")==-22 && put(fd,"2147483585")==-22);
    check(four(68,fd,1,4,0)==-14 && number(fd)==64);
    struct vector v[]={{"102",3},{"4\n",2}};
    check(call(62,fd,0,0)==0 && call(66,fd,v,2)==5 && number(fd)==1024);
    check(call(62,fd,0,0)==0 && call(65,fd,v,0)==0);
    check(put(fd,"2147483584")==10 && number(fd)==2147483584);
    word top[]={2147483584,2147483584};
    check(!call(164,7,top,0));
    check(call(25,fd,0,2147483583)==2147483583);
    check(call(25,fd,0,2147483584)==-22 && call(24,fd,2147483584,0)==-9);
    closefd(2147483583);
    long m=open(maximum,2);
    check(m>=0 && put(m,"9223372036854775807")==19 && put(m,"9223372036854775808")==-22);
    return 0;
}
static int limits(void){
    long fd=open(nr,2);
    word pair[]={2000000,2000000},old[2];
    check(fd>=0 && four(261,0,7,pair,0)==-1);
    check(put(fd,"2000000")==7 && !four(261,0,7,pair,old));
    check(old[0]==1024 && old[1]==1048576);
    check(call(24,0,1999999,0)==1999999 && call(24,0,2000000,0)==-9);
    check(put(fd,"512")==3 && four(261,0,7,pair,0)==-1);
    check(!four(261,0,7,0,old) && old[0]==2000000 && old[1]==2000000);
    pair[0]=pair[1]=512;
    check(!four(261,0,7,pair,0) && call(25,1999999,1,0)==0);
    check(call(24,0,512,0)==-9);
    return 0;
}
static int files(void){
    long fd=open(count,0),m=open(maximum,2);
    check(fd>=0 && m>=0);
    long old=number(fd);
    long other=open(nr,0),d=call(23,other,0,0);
    check(other>=0 && d>=0 && number(fd)==old+1);
    closefd(other);
    check(number(fd)==old+1);
    closefd(d);
    check(number(fd)==old);
    int pair[2];
    check(!call(59,pair,0,0) && number(fd)==old+2);
    closefd(pair[0]);closefd(pair[1]);
    check(put(m,"1")==1 && open(nr,0)>=0);
    check(!call(146,1000,0,0));
    check(open(nr,0)==-23 && call(19,0,0,0)==-23 && call(59,pair,0,0)==-23);
    check(call(198,1,2,0)==-23 && call(23,fd,0,0)>=0 && number(fd)==old+1);
    return 0;
}
static int inherit(void){
    long fd=open(nr,2);
    check(fd>=0 && put(fd,"2048")==4);
    long pid=call(220,17,0,0);
    if(!pid){
        check(number(fd)==2048 && put(fd,"4096")==4);
        check(!call(146,1000,0,0));
        check(put(fd,"1024")==-13 && number(fd)==4096);
        check(open(nr,2)==-13 && call(48,-100,nr,2)==-13 && open(nr,0)>=0);
        return 0;
    }
    check(reap(pid) && number(fd)==4096);
    return 0;
}
static int tasks(void){
    long fd=open(threads,2),p=open(pids,2);
    check(fd>=0 && p>=0 && number(fd)>289 && number(p)==4194304);
    check(put(fd,"0")==-22 && put(fd,"1073741824")==-22 && put(fd,"1073741823")==10
          && number(fd)==1073741823 && put(fd,"1")==1);
    check(call(220,17,0,0)==-11 && put(fd,"2")==1);
    long pid=call(220,17,0,0);
    if(!pid){ check(call(220,17,0,0)==-11);return 0; }
    check(reap(pid));
    check(put(p,"300")==-22 && put(p,"4194305")==-22 && put(p,"301")==3);
    for(int i=0;i<300;i++){
        pid=call(220,17,0,0);
        if(!pid)return 0;
        if(pid==-11)break;
        check(pid<301 && reap(pid));
    }
    check(pid==-11 && put(p,"400")==3);
    pid=call(220,17,0,0);
    if(!pid)return 0;
    check(pid==301 && reap(pid));
    return 0;
}
static int keys(void){
    long fd=open(quota,2);
    check(fd>=0 && put(fd,"0")==-22 && put(fd,"2")==1);
    long ring=call(219,1,0,0);
    check(ring>0 && six(217,"user","x","a",1,ring,0)>0);
    check(six(217,"user","y","b",1,ring,0)==-122);
    check(put(fd,"3")==1 && six(217,"user","y","c",1,ring,0)>0);
    long bytes=open("/proc/sys/kernel/keys/root_maxbytes",2);
    long user=open("/proc/sys/kernel/keys/maxbytes",2);
    check(bytes>=0 && number(bytes)==25000000 && user>=0 && number(user)==20000);
    check(put(bytes,"0")==-22 && put(user,"2147483648")==-22);
    // _ses plus NUL, two one-character names including NUL, two one-byte
    // payloads and two links cost 5 + 2*(2+1+4) = 19 bytes.
    check(put(fd,"9")==1 && put(bytes,"19")==2);
    long x=six(217,"user","x","c",1,ring,0);
    check(x>0 && six(217,"user","x","cc",2,ring,0)==-122);
    check(six(219,2,x,"cc",2,0,0)==-122 && six(219,11,x,buf,1,0,0)==1 && buf[0]=='c');
    check(!six(219,7,ring,0,0,0,0) && put(bytes,"11")==2);
    check(six(217,"user","x","a",1,ring,0)==-122);
    check(put(bytes,"12")==2 && six(217,"user","x","a",1,ring,0)>0);
    check(put(user,"10")==2 && !call(146,1000,0,0));
    check(put(user,"20")==-13);
    // The parent link still charges root, the payload belongs to the caller.
    check(six(217,"user","y","c",1,ring,0)==-122);
    return 0;
}
static int shadow(void){
    // An archive entry keeps its identity across a real proc mount.
    long old=open(nr,0);
    check(old>=0 && number(old)==987 && open(nr,2)==-30);
    check(!six(40,"proc","/proc","proc",0,0,0));
    long live=open(nr,2);
    check(live>=0 && number(live)==1048576 && put(live,"12345")==5);
    check(number(old)==987 && number(live)==12345);
    closefd(live);
    check(!call(39,"/proc",0,0) && number(open(nr,0))==987);
    check(!six(40,"proc","/a","proc",0,0,0));
    check(number(open("/a/sys/fs/nr_open",0))==12345);
    return 0;
}
static int mounted(void){
    long fd=open(nr,2);
    check(fd>=0 && !six(40,"proc","/a","proc",0,0,0));
    long view=open("/a/sys/fs/nr_open",2);
    check(view>=0 && put(view,"4096")==4 && number(fd)==4096);
    check(call(39,"/a",0,0)==-16 && !call(39,"/a",2,0));
    check(put(fd,"8192")==4 && number(view)==8192);
    check(!six(40,"proc","/a","proc",1,0,0));
    check(open("/a/sys/fs/nr_open",2)==-30 && open("/a/sys/fs/nr_open",0)>=0);
    return 0;
}
static int stream_backlog(void){
    const char addr[]={1,0,0,'m','a','x'};
    long fd=open("/proc/sys/net/core/somaxconn",2);
    check(fd>=0 && number(fd)==4096 && put(fd,"-1")==-22 && put(fd,"0")==1);
    long server=call(198,1,1|NB,0),a=call(198,1,1|NB,0),b=call(198,1,1|NB,0);
    check(server>=0 && a>=0 && b>=0 && !call(200,server,addr,sizeof addr));
    check(!call(201,server,-1,0) && !call(203,a,addr,sizeof addr));
    check(call(203,b,addr,sizeof addr)==-11);
    check(put(fd,"512")==3 && number(fd)==512 && call(203,b,addr,sizeof addr)==-11);
    check(!call(201,server,512,0) && !call(203,b,addr,sizeof addr));
    check(!call(201,server,0,0));
    check(call(202,server,0,0)>=0 && call(202,server,0,0)>=0 && call(202,server,0,0)==-11);
    return 0;
}
static int queue(int large){
    const char addr[]={1,0,0,'s','y','s'};
    long fd=open(dgrams,2);
    check(fd>=0 && (large?put(fd,"512")==3:put(fd,"1")==1));
    long rx=call(198,1,2|NB,0),tx=call(198,1,2|NB,0);
    check(rx>=0 && tx>=0 && !call(200,rx,addr,sizeof addr) && !call(203,tx,addr,sizeof addr));
    long ep=call(20,0,0,0);
    struct event ev={0x80000004,42},seen;
    check(ep>=0 && !ctl(ep,1,tx,&ev) && wait(ep,&seen,1,0)==1 && wait(ep,&seen,1,0)==0);
    check(put(fd,"10")==2);
    // Each sender also has an independent byte budget. Leave tx empty
    // so POLLOUT is testing the destination queue alone.
    int n=large?513:2;
    long sender=-1;
    for(int i=0;i<n;i++){
        if(i%48==0){
            sender=call(198,1,2|NB,0);
            check(sender>=0 && !call(203,sender,addr,sizeof addr));
        }
        check(call(64,sender,"x",1)==1);
    }
    check(call(64,tx,"x",1)==-11);
    struct pollfd item={tx,4,0};
    struct duration zero={0,0};
    check(!six(73,&item,1,&zero,0,0,0));
    check(call(63,rx,buf,1)==1 && six(73,&item,1,&zero,0,0,0)==1 && (item.ready&4));
    check(wait(ep,&seen,1,0)==1 && seen.data==42 && wait(ep,&seen,1,0)==0);
    check(call(64,tx,"x",1)==1);
    long pid=call(220,17,0,0);
    if(!pid){check(!later() && call(63,rx,buf,1)==1);return 0;}
    check(pid>0 && wait(ep,&seen,1,500)==1 && seen.data==42 && reap(pid));
    return 0;
}
static int cold(char k){
    long fd=four(56,-100,"tmp/blob",k=='w'?66:0,0600);
    check(fd>=0);
    if(k=='w'){
        check(four(68,fd,"123456\n",7,8188)==7);
        closefd(fd);
        return 0;
    }
    long p=six(222,0,12288,3,2,fd,0);
    check(p>0);
    closefd(fd);
    char *dst=(void*)(p+8188);
    long c=open(nr,2);
    check(c>=0);
    if(k=='i')check(call(64,c,dst,7)==7 && number(c)==123456);
    if(k=='o')check(get(c,dst,16)==8 && dst[6]=='6' && dst[7]=='\n');
    if(k=='d')check(!call(146,1000,0,0) && call(64,c,dst,7)==-13);
    return 0;
}
static int names(void){
    const char *host="/proc/sys/kernel/hostname";
    long fd=open(host,2),alias=call(23,fd,0,0),other=open(host,0);
    long domain=open("/proc/sys/kernel/domainname",2);
    char uts[390];
    check(fd>=0 && alias>=0 && other>=0 && domain>=0);
    check(get(fd,buf,sizeof buf)==7 && buf[0]=='t' && buf[6]=='\n');
    check(open("/proc/sys/kernel/ostype",2)==-13);
    check(get(open("/proc/sys/kernel/ostype",0),buf,sizeof buf)==6 && buf[0]=='L');
    check(get(open("/proc/sys/kernel/osrelease",0),buf,sizeof buf)>1 && buf[0]=='6');
    check(get(open("/proc/sys/kernel/version",0),buf,sizeof buf)>1 && buf[0]=='#');
    check(call(64,fd,"co",2)==2 && call(64,alias,"dex\nignored",11)==11);
    check(call(64,alias,"extra",5)==5 && call(62,fd,0,1)==13);
    check(four(67,fd,buf,2,4)==2 && buf[0]=='x' && buf[1]=='\n');
    check(!call(160,uts,0,0) && uts[65]=='c' && uts[69]=='x' && !uts[70]);
    struct duration zero={0,0};
    struct pollfd item[3]={{(int)alias,2,0},{(int)other,0,0},{(int)domain,2,0}};
    check(six(73,item,3,&zero,0,8,0)==2 && item[0].ready==10 && item[1].ready==8);
    item[0].fd=fd;
    check(!six(73,item,3,&zero,0,8,0));
    long ep=call(20,0,0,0);
    struct event e={0x80000002,42},result;
    check(ep>=0 && !ctl(ep,1,domain,&e) && !wait(ep,&result,1,0));
    for(int i=0;i<2;i++){
        check(!call(171,"home",4,0));
        check(wait(ep,&result,1,0)==1 && result.mask==10 && result.data==42);
        check(!wait(ep,&result,1,0));
    }
    check(get(domain,buf,128)==5 && buf[0]=='h');
    check(put(domain,"mydomain")==8 && !call(160,uts,0,0) && uts[325]=='m');
    check(wait(ep,&result,1,0)==1 && result.mask==10);
    check(!six(40,"proc","/a","proc",0,0,0));
    long view=open("/a/sys/kernel/hostname",2);
    check(view>=0 && four(68,view,"X\0Y",3,2)==3 && get(fd,buf,128)==4 && buf[2]=='X');
    for(int i=0;i<70;i++)buf[i]='z';
    check(four(68,view,buf,70,0)==70 && get(fd,buf,128)==65 && buf[64]=='\n');
    check(!call(170,"node",4,0) && get(view,buf,128)==5 && buf[3]=='e');
    check(!call(146,1000,0,0) && open(host,2)==-13 && put(view,"no")==-13);
    return 0;
}
#define pipe_max "/proc/sys/fs/pipe-max-size"
#define pipe_soft "/proc/sys/fs/pipe-user-pages-soft"
#define pipe_hard "/proc/sys/fs/pipe-user-pages-hard"
#define size_of_pipe(fd) call(25,fd,1032,0)
#define resize_pipe(fd,n) call(25,fd,1031,n)

// Run separately from the native metadata checks. Requires the default
// 4 KiB page profile and an unprivileged UID with spare pipe capacity.
// Only empty pipe rings are allocated. No native sysctl is changed.
static int pipe_pressure(void){
    if(call(174,0,0,0)==0)check(!call(146,1000,0,0));
    int a=open(pipe_max,0),b=open(pipe_soft,0),c=open(pipe_hard,0);
    check(a>=0 && b>=0 && c>=0);
    check(number(a)==1048576 && number(b)==16384 && number(c)==0);
    closefd(a);closefd(b);closefd(c);
    int pipes[96][2],n=0,reduced=0;
    while(n<96 && reduced<9){
        int *p=pipes[n++];
        check(!call(59,p,0,0));
        long bytes=size_of_pipe(p[0]);
        if(bytes==8192){reduced++;continue;}
        check(bytes==65536 && !reduced);
        long grown=resize_pipe(p[1],1048576);
        check(grown==1048576 || grown==-1);
    }
    check(reduced==9 && resize_pipe(pipes[n-1][1],16384)==-1);
    check(resize_pipe(pipes[0][1],4096)==4096);
    check(resize_pipe(pipes[n-1][0],65536)==65536);
    for(int i=0;i<n;i++){closefd(pipes[i][0]);closefd(pipes[i][1]);}
    int pair[2];
    check(!call(59,pair,0,0) && size_of_pipe(pair[0])==65536);
    return 0;
}

// Guest only. Each test boots with a private policy and UID directory.
static int pipe_policy(void){
    int h=open(pipe_hard,2),s=open(pipe_soft,2),m=open(pipe_max,2);
    check(h>=0 && s>=0 && m>=0);
    check(put(s,"4294967296")==10 && number(s)==4294967296L);
    check(put(m,"4097")==4 && number(m)==8192);
    check(put(m,"32769")==5 && number(m)==65536);
    check(put(h,"18")==2 && put(s,"16")==2);
    call(166,0,0,0);
    check(!six(40,"tmpfs","/a","tmpfs",0,0,0));
    check(!four(33,-100,"a/q",0010666,0));
    int p[2],q[2],extra[2];
    check(!call(59,extra,0,0) && resize_pipe(extra[1],131072)==131072);
    check(!call(146,1000,0,0));
    check(put(h,"0")==-13 && open(pipe_soft,2)==-13);
    check(call(59,-1,0,0)==-14);
    check(!call(59,p,0x10000|NB,0) && size_of_pipe(p[0])==65536);
    check(!call(59,q,0,0) && size_of_pipe(q[1])==8192);
    check(call(59,extra,0,0)==-23 && open("a/q",2|NB)==-12);
    check(resize_pipe(q[0],16384)==-1 && size_of_pipe(q[0])==8192);
    check(call(64,p[1],"x",1)==1 && call(64,p[1],"y",1)==1);
    check(resize_pipe(p[1],4096)==-16 && call(59,extra,0,0)==-23);
    int alias=call(23,p[0],0,0);
    check(alias>=0);
    closefd(p[0]);closefd(p[1]);
    check(call(59,extra,0,0)==-23);
    closefd(alias);
    check(resize_pipe(q[0],65536)==65536);
    int f=open("a/q",2|NB),g=open("a/q",2|NB);
    check(f>=0 && g>=0 && size_of_pipe(f)==8192);
    closefd(f);
    check(call(59,extra,0,0)==-23);
    closefd(g);
    check(!call(59,p,0,0) && size_of_pipe(p[0])==8192);
    long pid=call(220,17,0,0);
    if(!pid){
        closefd(p[0]);closefd(p[1]);
        check(call(59,extra,0,0)==-23);
        return 0;
    }
    check(reap(pid));
    closefd(p[0]);closefd(p[1]);
    check(!call(59,p,0,0));
    return 0;
}
int main(int argc,char **argv){
    check(argc==2);
    switch(argv[1][0]){
        case 'g':return pipe_pressure();
        case 'h':return pipe_policy();
        case 'u':return names();
        case 'a':return basics();
        case 'r':return readonly();
        case 'n':return numeric();
        case 'l':return limits();
        case 'f':return files();
        case 'p':return inherit();
        case 't':return tasks();
        case 'k':return keys();
        case 'm':return mounted();
        case 'z':return shadow();
        case 'c':return stream_backlog();
        case 'q':return queue(0);
        case 'b':return queue(1);
        case 'w':case 'i':case 'o':case 'd':return cold(argv[1][0]);
        case 's':{
            long f=open(nr,0),g=open(dgrams,0);
            check(f>=0 && g>=0 && number(f)==2147483584 && number(g)==512);
            return 0;
        }
        default:return 2;
    }
}
