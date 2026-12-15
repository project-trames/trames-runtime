// SPDX-License-Identifier: GPL-3.0-or-later
#include "arm_probe.h"
#define cwd (-100)
#define create(t) call(198,1,t,0)
#define bind(fd,p) call(200,fd,p,sizeof(p))
#define connect(fd,p) call(203,fd,p,sizeof(p))
#define listen(fd) call(201,fd,4,0)
#define accept(fd) call(202,fd,0,0)
#define receive(fd,p,n) four(207,fd,p,n,64)
#define put(fd,p,n) call(64,fd,p,n)
#define sendto(fd,p,n,addr) six(206,fd,p,n,0,addr,sizeof(addr))
#define open(name,flags) four(56,cwd,name,flags,0600)
#define unlink(name) call(35,cwd,name,0)
#define node(name,mode) four(33,cwd,name,mode,0)
#define rename(old,next) four(38,cwd,old,cwd,next)
#define move(old,next,f) six(276,cwd,old,cwd,next,f,0)
#define stat(path,p) four(79,cwd,path,p,0)
#define fstat(fd,p) call(80,fd,p,0)
#define pread(fd,p,n) four(67,fd,p,n,0)
#define fresh (2|64|128)
#define pathonly 0x200000
#define nofollow 0x8000
struct meta {
    word dev, ino;
    unsigned mode,links,uid,gid;
    word rdev,pad,size,rest[9];
};
_Static_assert(sizeof(struct meta)==128,"arm64 stat");
static const char a[]="\1\0a",b[]="\1\0b",dot[]="\1\0./a",twin[]="\1\0a\0ignored";
static char buf[1024];
static struct meta x,y;
static int linked(int type){
    long server=create(type),client=create(type),other=create(type);
    check(server>=0 && client>=0 && other>=0);
    check(!bind(server,a) && !listen(server));
    check(bind(other,dot)==-98 && !connect(client,dot));
    long peer=accept(server);
    check(peer>=0 && put(client,"x",1)==1 && receive(peer,buf,1)==1 && buf[0]=='x');
    int len=sizeof buf;
    check(!call(205,client,buf,&len) && len==sizeof a && buf[2]=='a');
    check(!unlink("a") && connect(other,a)==-2);
    check(put(peer,"y",1)==1 && receive(client,buf,1)==1 && buf[0]=='y');
    return 0;
}
static int datagrams(void){
    long s=create(2),c=create(2),d=create(2);
    check(!bind(s,dot) && !bind(c,b) && sendto(c,"ok",2,a)==2);
    int len=32;
    check(six(207,s,buf,3,64,buf+8,&len)==2 && buf[1]=='k' && buf[10]=='b');
    check(len==sizeof b && !connect(c,a) && !unlink("a"));
    check(!bind(d,a) && put(c,"o",1)==1 && receive(s,buf,1)==1 && buf[0]=='o');
    check(receive(d,buf,1)==-11);
    check(sendto(c,"n",1,a)==1 && receive(d,buf,1)==1 && buf[0]=='n');
    return 0;
}
static int metadata(void){
    long s=create(1);
    call(166,0077,0,0);
    check(!bind(s,twin) && !stat("a",&x));
    check(x.mode==0140700 && x.links==1 && !x.size && x.uid==call(175,0,0,0));
    check(open("a",0)==-6 && open("a",fresh)==-17 && open("a",0x4000)==-20);
    long fd=open("a",pathonly);
    check(fd>=0 && !fstat(fd,&y) && x.ino==y.ino && x.mode==y.mode);
    check(!unlink("a") && !fstat(fd,&y) && y.links==0);
    long file=open("a",fresh);
    check(file>=0 && !stat("a",&y) && x.ino!=y.ino && (y.mode&0170000)==0100000);
    check(!fstat(fd,&y) && x.ino==y.ino && x.mode==y.mode);
    return 0;
}
static int rebind(void){
    long old=create(1),next=create(1),client=create(1);
    check(!bind(old,a) && !listen(old) && !connect(client,a));
    long peer=accept(old);
    check(peer>=0 && !stat("a",&x) && !unlink("a") && !bind(next,a) && !listen(next));
    check(!stat("a",&y) && x.ino!=y.ino);
    long c2=create(1);
    check(!connect(c2,dot));
    long p2=accept(next);
    check(p2>=0 && put(c2,"B",1)==1 && receive(peer,buf,1)==-11);
    check(put(client,"A",1)==1 && receive(p2,buf,1)==1 && buf[0]=='B');
    check(receive(peer,buf,1)==1 && buf[0]=='A');
    return 0;
}
static int stale(void){
    long server=create(1),client=create(1);
    check(!bind(server,a) && !listen(server));
    closefd(server);
    check(connect(client,a)==-111 && bind(client,dot)==-98 && !stat("a",&x));
    check(!unlink("a") && !bind(client,a));
    return 0;
}
static int rename_live(void){
    long server=create(1),client=create(1);
    check(!bind(server,dot) && !listen(server) && !stat("a",&x));
    check(!rename("a","b") && stat("a",&y)==-2 && !stat("b",&y) && x.ino==y.ino);
    check(connect(client,a)==-2 && !connect(client,b));
    int len=sizeof buf;
    check(!call(204,server,buf,&len) && len==sizeof dot && buf[4]=='a');
    check(!call(205,client,buf,&len) && len==sizeof dot && buf[4]=='a');
    return 0;
}
static int switch_names(void){
    long s=create(2),t=create(2),c=create(2);
    check(!bind(s,a) && !bind(t,b));
    check(move("a","b",1)==-17 && move("a","missing",2)==-2);
    check(move("a","b",3)==-22 && !move("a","b",2));
    check(sendto(c,"b",1,a)==1 && receive(t,buf,1)==1 && buf[0]=='b');
    check(sendto(c,"a",1,b)==1 && receive(s,buf,1)==1 && buf[0]=='a');
    check(!rename("b","a") && sendto(c,"n",1,a)==1 && receive(s,buf,1)==1);
    check(sendto(c,"x",1,b)==-2 && receive(t,buf,1)==-11);
    return 0;
}
static int orphan(void){
    long fd=open("a",fresh),copy=call(23,fd,0,0);
    check(fd>=0 && copy>=0 && put(fd,"old",3)==3 && !fstat(fd,&x));
    closefd(fd);
    check(!unlink("a") && stat("a",&y)==-2);
    long next=open("a",fresh);
    check(next>=0 && put(next,"new",3)==3 && !fstat(next,&y) && x.ino!=y.ino);
    check(put(copy,"!",1)==1 && !fstat(copy,&y) && !y.links && y.size==4);
    check(pread(copy,buf,8)==4 && buf[0]=='o' && buf[3]=='!');
    check(pread(next,buf,8)==3 && buf[0]=='n');
    closefd(copy);
    check(!rename("a","b") && !node("a",0100644));
    check(!stat("a",&y) && !y.size);
    return 0;
}
static int replace(void){
    long first=open("a",fresh),second=open("b",fresh);
    check(first>=0 && second>=0 && put(first,"x",1)==1 && put(second,"y",1)==1);
    check(!rename("a","b") && !stat("b",&x) && !fstat(first,&y) && x.ino==y.ino);
    check(!fstat(second,&y) && !y.links && y.ino!=x.ino);
    check(!move("b","b",0) && pread(second,buf,1)==1 && buf[0]=='y');
    check(!unlink("b") && put(second,"2",1)==1);
    check(pread(first,buf,2)==1 && buf[0]=='x');
    return 0;
}
static int nodes(void){
    long c=create(1),d=create(2);
    check(!node("a",0140600) && !stat("a",&x) && x.mode==0140600);
    check(connect(c,a)==-111 && bind(c,a)==-98 && node("a",0600)==-17);
    check(call(35,cwd,"a",0x200)==-20 && call(35,cwd,"a",4)==-22);
    check(!unlink("a") && !bind(d,a) && connect(c,a)==-91);
    check(!unlink("a") && !node("a",0600) && connect(c,a)==-111);
    return 0;
}
static int iterate(void){
    long s=create(1),dir=open(".",0x4000);
    check(dir>=0 && !bind(s,a) && !stat("a",&x));
    int size=call(61,dir,buf,sizeof buf),seen=0;
    check(size>0);
    for(int i=0;i<size;){
        char *p=buf+i;
        int span=*(unsigned short *)(p+16);
        check(span>=24 && i+span<=size);
        if(p[19]=='a' && !p[20]){
            check(p[18]==12 && *(word*)p==x.ino);
            seen++;
        }
        i+=span;
    }
    check(seen==1 && !call(35,dir,"a",0));
    check(!four(33,dir,"a",0100600,0) && !four(38,dir,"a",dir,"b"));
    check(!four(79,dir,"b",&x,0) && (x.mode&0170000)==0100000);
    return 0;
}
static int churn(void){
    for(int i=0;i<40;i++){
        long s=create(1);
        check(s>=0 && !bind(s,a) && !unlink("a"));
        closefd(s);
        long fd=open("a",fresh);
        check(fd>=0 && !fstat(fd,&x) && !x.size && put(fd,"a",1)==1 && !unlink("a"));
        closefd(fd);
    }
    return 0;
}
static int inherited(void){
    long s=create(1);
    check(!bind(s,a) && !listen(s));
    long child=call(220,17,0,0);
    if(!child){
        closefd(s);
        long c=create(1);
        check(!later() && !connect(c,dot) && put(c,"z",1)==1);
        return 0;
    }
    long p=accept(s);
    check(p>=0 && call(63,p,buf,1)==1 && buf[0]=='z' && reap(child));
    return 0;
}
static int rights(void){
    int pair[2];
    check(!four(199,1,1,0,pair));
    long fd=open("a",fresh);
    check(fd>=0 && put(fd,"old",3)==3);
    struct vector v={buf,1};
    struct {word len; int level,type,fd;} r={20,1,1,fd};
    struct {void *name; word size; struct vector *v; word n; void *control; word cap; unsigned flags;}
        m={0,0,&v,1,&r,sizeof r,0};
    check(call(211,pair[0],&m,0)==1 && !unlink("a"));
    closefd(fd);
    long other=open("a",fresh);
    check(other>=0 && put(other,"new",3)==3 && call(212,pair[1],&m,0)==1);
    check(pread(r.fd,buf,3)==3 && buf[0]=='o' && !fstat(r.fd,&x) && !x.links);
    check(pread(other,buf,3)==3 && buf[0]=='n');
    return 0;
}
static int prepare(void){
    long s=create(1);
    check(!bind(s,a) && !listen(s) && !rename("a","b"));
    long fd=open("a",fresh);
    check(fd>=0 && put(fd,"x",1)==1 && !call(81,0,0,0));
    return 0;
}
static int recover(void){
    long c=create(1);
    check(!stat("b",&x) && (x.mode&0170000)==0140000 && connect(c,b)==-111);
    check(bind(c,b)==-98 && !unlink("b") && !bind(c,b));
    long fd=open("a",0);
    check(fd>=0 && pread(fd,buf,1)==1 && buf[0]=='x');
    check(!unlink("a") && !unlink("b") && !call(81,0,0,0));
    return 0;
}
static int absent(void){
    check(stat("a",&x)==-2 && stat("b",&x)==-2);
    return 0;
}
static int limits(void){
    long fd=open("a",fresh);
    check(fd>=0 && put(fd,"12345678",8)==8 && !unlink("a"));
    long second=open("a",fresh);
    check(second>=0 && put(second,"a",1)==-28 && !fstat(second,&x) && !x.size);
    closefd(fd);
    check(put(second,"a",1)==1 && pread(second,buf,2)==1 && buf[0]=='a');
    return 0;
}
static int concurrent(int delayed){
    long s=create(1),child=call(220,17,0,0);
    if(!child){
        const char automatic[]={1,0};
        long local=create(2),other=create(2);
        check(!later() && !bind(local,automatic));
        if(delayed) check(stat("a",&x)==-2);
        check(!bind(other,b));
        return 0;
    }
    check(child>0 && !bind(s,a) && !listen(s) && reap(child));
    long c=create(1);
    check(!stat("b",&x) && (x.mode&0170000)==0140000);
    check(!connect(c,a) && accept(s)>=0);
    return 0;
}
#define mkdir(p) call(34,cwd,p,0755)
#define rmdir(p) call(35,cwd,p,0x200)
#define symlink(target,p) call(36,target,cwd,p)
#define link(old,p) six(37,cwd,old,cwd,p,0,0)
#define lstat(p,m) four(79,cwd,p,m,0x100)
#define readlink(p) four(78,cwd,p,buf,sizeof buf)
#define chdir(p) call(49,p,0,0)
#define getcwd() call(17,buf,sizeof buf,0)
#define directory(p) open(p,0x4000)
static int suffix(const char *end,int n){
    int size=getcwd();
    if(size<n)return 0;
    for(int i=0;i<n;i++)if(buf[size-n+i]!=end[i])return 0;
    return 1;
}
static int parent_move(void){
    check(!mkdir("a/") && !mkdir("a/b") && !mkdir("c"));
    long fd=directory("a/b");
    check(fd>=0 && !call(50,fd,0,0) && !stat(".",&x) && x.links==2);
    check(!stat("..",&y) && y.links==3);
    check(!rename("../../a","../../c/m") && suffix("/tmp/c/m/b",11));
    check(!stat("../../m/b",&y) && x.ino==y.ino);
    check(!call(34,fd,"sub",0700) && !stat("sub",&y));
    check(!four(38,fd,"sub",fd,"../peer") && !stat("../peer",&y));
    check(!call(35,fd,"../peer",0x200));
    return 0;
}
static int detached(void){
    long base=directory(".");
    check(base>=0 && !mkdir("a") && !mkdir("a/b") && !chdir("a/b"));
    check(!stat(".",&x) && !stat("..",&y));
    word parent=y.ino;
    check(!call(35,base,"a/b",0x200) && !call(35,base,"a",0x200));
    check(!call(34,base,"a",0700) && getcwd()==-2 && mkdir("bad")==-2);
    check(!stat(".",&y) && y.links==0 && y.ino==x.ino);
    check(!chdir("..") && !stat(".",&y) && y.ino==parent && getcwd()==-2);
    check(!chdir("..") && suffix("/tmp",5) && !stat("a",&x) && x.ino!=parent);
    return 0;
}
static int scoped(void){
    check(!mkdir("a") && !mkdir("b"));
    long left=directory("a"),right=directory("b");
    check(left>=0 && right>=0 && !call(36,"../a/f",right,"pointer"));
    long file=four(56,right,"pointer",66,0600);
    check(file>=0 && put(file,"abc",3)==3 && !fstat(file,&x));
    check(!four(79,left,"f",&y,0) && x.ino==y.ino);
    check(four(78,right,"pointer",buf,4)==4 && buf[3]=='a');
    check(!four(38,left,"f",right,"moved") && stat("b/pointer",&y)==-2);
    check(!stat("b/moved",&y) && x.ino==y.ino && open("b/pointer",fresh)==-17);
    return 0;
}
static int cycle(void){
    check(!symlink("b","a") && !symlink("a","b"));
    check(open("a",0)==-40 && stat("b",&x)==-40 && readlink("a")==1 && buf[0]=='b');
    check(!unlink("a") && !symlink("missing","a") && open("b",0)==-2);
    check(open("b",nofollow)==-40 && open("b",fresh)==-17);
    long fd=open("b",pathonly|nofollow);
    check(fd>=0 && !unlink("b") && four(78,fd,"",buf,8)==1 && buf[0]=='a');
    check(!fstat(fd,&x) && x.links==0 && x.size==1);
    return 0;
}
static int aliases(void){
    long fd=open("f",fresh);
    check(fd>=0 && put(fd,"abc",3)==3 && !mkdir("dir") && !link("f","dir/file"));
    check(!fstat(fd,&x) && !stat("dir/file",&y) && y.links==2 && x.ino==y.ino);
    check(!rename("f","dir/file") && !stat("f",&y) && y.links==2);
    check(!unlink("f") && !fstat(fd,&y) && y.links==1);
    check(put(fd,"d",1)==1);
    closefd(fd);
    long other=open("f",fresh),alias=open("dir/file",2);
    check(other>=0 && alias>=0 && put(other,"x",1)==1);
    check(pread(alias,buf,5)==4 && buf[3]=='d' && !fstat(alias,&y) && y.ino==x.ino);
    check(!link("dir/file","alias") && !call(45,"alias",1,0));
    check(!fstat(alias,&y) && y.size==1 && y.links==2);
    check(pread(other,buf,1)==1 && buf[0]=='x');
    return 0;
}
static int link_flags(void){
    long fd=open("f",fresh);
    check(fd>=0 && !symlink("f","sym") && !link("sym","raw"));
    check(!lstat("raw",&x) && x.links==2 && (x.mode&0170000)==0120000);
    check(!six(37,cwd,"sym",cwd,"follow",0x400,0));
    check(!stat("follow",&x) && !fstat(fd,&y) && x.ino==y.ino && x.links==2);
    check(six(37,cwd,"sym",cwd,"invalid",4,0)==-22 && link("f","raw")==-17);
    check(!mkdir("dir") && link("dir","bad")==-1);
    check(!unlink("sym") && readlink("raw")==1);
    return 0;
}
static int directory_errors(void){
    check(!mkdir("d") && !mkdir("d/sub") && !symlink("d","alias"));
    check(rmdir("d")==-39 && unlink("d")==-21 && rmdir("alias/")==-20);
    check(rename("d","d/self")==-22 && rename("d","d/sub/self")==-22);
    check(!stat("d/sub",&x) && mkdir("d/sub")==-17);
    check(!rmdir("d/sub/") && !rmdir("d") && stat("alias",&x)==-2);
    check(!unlink("alias") && mkdir("missing/child")==-2);
    return 0;
}
static int exchange_tree(void){
    check(!mkdir("left") && !mkdir("right") && !mkdir("left/tree"));
    long dir=directory("left/tree"),file=open("right/file",fresh);
    check(dir>=0 && file>=0 && !move("left/tree","right/file",2));
    check(!call(50,dir,0,0) && suffix("/tmp/right/file",16));
    check(!fstat(file,&x) && !stat("../../left/tree",&y) && x.ino==y.ino);
    check(!stat("..",&x) && x.links==3 && !stat("../../left",&x) && x.links==2);
    return 0;
}
static int enumerated(void){
    long f=open("f",fresh);
    check(f>=0 && !mkdir("d") && !link("f","d/alias") && !symlink("alias","d/to"));
    check(!mkdir("d/sub") && !fstat(f,&x));
    long d=directory("d");
    int seen=0;
    for(;;){
        long n=call(61,d,buf,32);
        check(n>=0);
        if(!n)break;
        check(n==*(unsigned short*)(buf+16));
        if(buf[19]=='a'){check(buf[18]==8 && *(word*)buf==x.ino);seen|=1;}
        if(buf[19]=='t'){check(buf[18]==10);seen|=2;}
        if(buf[19]=='s'){check(buf[18]==4);seen|=4;}
    }
    check(seen==7);
    return 0;
}
static int socket_alias(void){
    const char path[]="\1\0d/socket",alias[]="\1\0alias",via[]="\1\0via";
    long s=create(2),c=create(2);
    check(!mkdir("d") && !bind(s,path) && !link("d/socket","alias"));
    check(!symlink("alias","via") && !unlink("d/socket") && !rmdir("d"));
    check(sendto(c,"a",1,alias)==1 && sendto(c,"b",1,via)==1);
    check(receive(s,buf,1)==1 && buf[0]=='a' && receive(s,buf,1)==1 && buf[0]=='b');
    return 0;
}
static int prepare_tree(void){
    check(!mkdir("top") && !mkdir("top/sub") && !mkdir("other"));
    long f=open("top/sub/file",fresh);
    check(f>=0 && put(f,"abcd",4)==4 && !link("top/sub/file","other/alias"));
    check(!symlink("../other/alias","top/to") && !rename("top","moved"));
    check(!call(81,0,0,0));
    return 0;
}
static int recover_tree(void){
    long f=open("moved/to",0);
    check(f>=0 && pread(f,buf,5)==4 && buf[3]=='d');
    check(!fstat(f,&x) && !stat("moved/sub/file",&y) && x.ino==y.ino && y.links==2);
    check(!unlink("moved/sub/file") && !rmdir("moved/sub") && !unlink("moved/to"));
    check(!rmdir("moved") && !rename("other/alias","survivor") && !rmdir("other"));
    check(!call(81,0,0,0));
    return 0;
}
static int check_tree(void){
    check(stat("moved",&x)==-2 && stat("other",&x)==-2 && !stat("survivor",&x));
    check(x.links==1 && x.size==4);
    return 0;
}
static int cwd_fork(void){
    int ends[2];
    check(!call(59,ends,0,0) && !mkdir("d") && !chdir("d") && !stat(".",&x));
    long child=call(220,17,0,0);
    if(!child){
        closefd(ends[1]);
        check(call(63,ends[0],buf,1)==1);
        check(getcwd()==-2 && !stat(".",&y) && x.ino==y.ino && y.links==0);
        check(!chdir("..") && !stat("d",&y) && x.ino!=y.ino);
        return 0;
    }
    closefd(ends[0]);
    check(child>0 && !chdir("..") && !rmdir("d") && !mkdir("d"));
    check(put(ends[1],"x",1)==1 && reap(child));
    return 0;
}
static int deep(void){
    const char segment[]="a-very-long-directory-segment-0123456789";
    for(int i=0;i<5;i++)check(!mkdir(segment) && !chdir(segment));
    check(getcwd()>200 && open("file",fresh)>=0 && !symlink("file","sym"));
    check(!stat("sym",&x) && !stat("../a-very-long-directory-segment-0123456789/file",&y));
    check(x.ino==y.ino);
    return 0;
}
static int empty_path(void){
    long f=open("f",fresh);
    check(f>=0 && !link("f","alias") && !unlink("f"));
    check(!six(37,f,"",cwd,"next",0x1000,0) && !stat("next",&x) && x.links==2);
    check(!unlink("alias") && !unlink("next") && six(37,f,"",cwd,"again",0x1000,0)==-2);
    return 0;
}
// A cold 141-entry directory and a single unrelated sibling. The
// last open file survives unlink, then its slot can be reused above 127.
static void numbered(char *name,int i){
    name[0]='f'; name[1]='0'+i/100; name[2]='0'+i/10%10; name[3]='0'+i%10; name[4]=0;
}
static void longest(char *name){
    for(int i=0;i<255;i++)name[i]='z';
    name[255]=0;
}
static int full(void){
    check(!mkdir("tree") && !mkdir("sibling") && !chdir("tree"));
    char name[256];
    for(int i=0;i<140;i++){
        numbered(name,i);
        check(!node(name,0100600));
    }
    long held=open("f139",2);
    check(held>=0 && put(held,"old",3)==3 && !unlink("f139"));
    long replacement=open("f139",fresh);
    check(replacement>=0 && put(replacement,"new",3)==3 && !fstat(held,&x) && !x.links);
    check(!fstat(replacement,&y) && x.ino!=y.ino);
    check(pread(held,buf,3)==3 && buf[0]=='o');
    closefd(held);
    long s=create(1);
    check(!bind(s,a) && !stat("a",&x) && !unlink("a"));
    longest(name);
    check(!node(name,0100600));
    check(!link("f139","../sibling/other") && !symlink("tree/f139","../current"));
    return 0;
}
static int targeted(void){
    // A missing name is cached without touching any siblings.
    check(stat("tree/none",&x)==-2 && stat("tree/none",&x)==-2);
    long fd=open("tree/f139",0);
    check(fd>=0 && pread(fd,buf,3)==3 && buf[0]=='n' && !fstat(fd,&x));
    check(x.links==2 && !stat("tree/f139",&y) && x.ino==y.ino);
    return 0;
}
static int paged(void){
    char name[256],seen[140]={0};
    longest(name);
    check(!chdir("tree") && !stat("f139",&x));
    long dir=directory(".");
    check(dir>=0);
    int dots=0,files=0,wide=0;
    for(;;){
        long n=call(61,dir,buf,280);
        check(n>=0);
        if(!n)break;
        for(long off=0;off<n;){
            char *p=buf+off,*leaf=p+19;
            unsigned span=*(unsigned short *)(p+16);
            check(span>=24 && off+span<=n);
            if(*leaf=='.')dots++;
            else if(*leaf=='z'){
                check(span==280 && !leaf[255]);
                for(int j=0;j<255;j++)check(leaf[j]==name[j]);
                wide++;
            } else {
                check(*leaf=='f' && !leaf[4] && p[18]==8);
                int j=100*(leaf[1]-'0')+10*(leaf[2]-'0')+leaf[3]-'0';
                check(j>=0 && j<140 && !seen[j]);
                if(j==139)check(*(word*)p==x.ino);
                seen[j]=1;
                files++;
            }
            off+=span;
        }
    }
    check(dots==2 && files==140 && wide==1);
    check(!call(62,dir,0,0) && call(61,dir,buf,32)>0);
    check(!stat(name,&x) && stat("none",&x)==-2);
    return 0;
}
static int hidden_alias(void){
    long f=open("tree/f139",0);
    check(f>=0 && !unlink("tree/f139") && !fstat(f,&x) && x.links==1);
    // No Guest lookup of sibling/other has occurred in this VM.
    check(!six(37,f,"",cwd,"again",0x1000,0));
    check(!stat("sibling/other",&y) && x.ino==y.ino && y.links==2);
    check(!stat("again",&x) && x.ino==y.ino && x.links==2);
    return 0;
}
static int identity(void){
    // This VM has never looked up the other name. Recycling the last
    // known grant must not change the inode observed through that alias.
    check(!stat("again",&x) && x.links==2 && !unlink("again"));
    check(!mkdir("replacement"));
    check(!stat("sibling/other",&y) && y.links==1 && x.ino==y.ino);
    return 0;
}
static int cold_batch(void){
    struct message {
        const char *name; word len; struct vector *vec; word count;
        void *control; word cap; unsigned flags;
    };
    struct multi { struct message msg; unsigned written; };
    _Static_assert(sizeof(struct multi)==64,"AArch64 mmsghdr");
    const char via[]="\1\0via",missing[]="\1\0missing";
    long server=create(2),client=create(2);
    check(!bind(server,a));
    struct vector data[]={{"x",1},{"y",1},{"z",1}};
    struct multi packets[]={
        {{a,sizeof a,data,1,0,0,0},0},
        {{via,sizeof via,data+1,1,0,0,0},0},
        {{missing,sizeof missing,data+2,1,0,0,0},0},
    };
    check(four(269,client,packets,3,0)==2);
    check(packets[0].written==1 && packets[1].written==1 && !packets[2].written);
    check(receive(server,buf,1)==1 && buf[0]=='x');
    check(receive(server,buf,1)==1 && buf[0]=='y');
    check(receive(server,buf,1)==-11);
    return 0;
}
static int open_how(void){
    word h[4]={0};
    check(four(437,cwd,1,1,23)==-22 && four(437,cwd,1,1,4097)==-7);
    check(four(437,cwd,".",1,24)==-14);
    h[3]=1;
    check(four(437,cwd,1,h,32)==-7);
    h[3]=0;
    h[0]=1UL<<32;
    check(four(437,cwd,1,h,24)==-22);
    h[0]=0;h[1]=0600;
    check(four(437,cwd,".",h,24)==-22);
    h[1]=0;h[2]=24;
    check(four(437,cwd,".",h,24)==-22);
    check(!mkdir("dir") && !mkdir("dir/sub"));
    int d=open("dir",pathonly|0x4000);
    check(d>=0);
    h[0]=fresh;h[1]=0600;h[2]=32;
    check(four(437,d,"item",h,24)==-11);
    h[2]=8;
    int f=four(437,d,"sub/../item",h,32);
    check(f>=0 && !fstat(f,&x));
    check(!symlink("/item","dir/absolute") && !symlink("item","dir/relative"));
    check(!symlink("../dir/item","dir/escape"));
    h[0]=h[1]=0;
    check(four(437,d,"../dir/item",h,24)==-18);
    check(four(437,d,"escape",h,24)==-18);
    check(four(437,d,"absolute",h,24)==-18);
    check(four(437,d,"/item",h,24)==-18);
    h[2]=16;
    int inside=four(437,d,"/../../absolute",h,24);
    check(inside>=0 && !fstat(inside,&y) && x.ino==y.ino);
    h[2]=4;
    check(four(437,d,"relative",h,24)==-40);
    h[0]=pathonly|nofollow;
    int link=four(437,d,"relative",h,24);
    check(link>=0 && !fstat(link,&y) && (y.mode&0xf000)==0xa000);
    h[0]=0;h[2]=2;
    int normal=four(437,d,"relative",h,24);
    check(normal>=0 && !fstat(normal,&y) && x.ino==y.ino);
    check(four(437,cwd,"/proc/self/exe",h,24)==-40);
    h[2]=1;
    check(four(437,cwd,"/proc",h,24)==-18);
    h[2]=32;
    check(four(437,d,"item",h,24)>=0);
    h[0]=0x200;
    check(four(437,d,"item",h,24)==-11);
    return 0;
}
int main(int argc,char **argv){
    if(argc!=2 || call(49,"tmp",0,0))return 254;
    switch(argv[1][0]){
        case 'a': return linked(1);
        case 'b': return linked(5);
        case 'c': return datagrams();
        case 'd': return metadata();
        case 'e': return rebind();
        case 'f': return stale();
        case 'g': return rename_live();
        case 'h': return switch_names();
        case 'i': return orphan();
        case 'j': return replace();
        case 'k': return nodes();
        case 'l': return iterate();
        case 'm': return churn();
        case 'n': return inherited();
        case 'o': return rights();
        case 'p': return prepare();
        case 'q': return recover();
        case 'r': return absent();
        case 's': return full();
        case 'T': check(!symlink("a","via")); return 0;
        case 'U': return cold_batch();
        case 'V': return identity();
        case 'W': return open_how();
        case 'Q': return targeted();
        case 'R': return paged();
        case 'S': return hidden_alias();
        case 't': return limits();
        case 'u': return concurrent(1);
        case 'v': return concurrent(0);
        case 'A': return parent_move();
        case 'B': return detached();
        case 'C': return scoped();
        case 'D': return cycle();
        case 'E': return aliases();
        case 'F': return link_flags();
        case 'G': return directory_errors();
        case 'H': return exchange_tree();
        case 'I': return enumerated();
        case 'J': return socket_alias();
        case 'K': return prepare_tree();
        case 'L': return recover_tree();
        case 'M': return check_tree();
        case 'N': return cwd_fork();
        case 'O': return deep();
        case 'P': return empty_path();
        default:return 253;
    }
}
