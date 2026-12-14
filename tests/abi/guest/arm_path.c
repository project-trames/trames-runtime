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
static int full(void){
    char name[]="f0";
    for(int i=0;i<16;i++){
        name[1]='A'+i;
        check(!node(name,0100600));
    }
    long s=create(1);
    check(bind(s,a)==-28 && stat("a",&x)==-2);
    check(!unlink("fH") && !bind(s,a) && !stat("a",&x));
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
        case 't': return limits();
        case 'u': return concurrent(1);
        case 'v': return concurrent(0);
        default:return 253;
    }
}
