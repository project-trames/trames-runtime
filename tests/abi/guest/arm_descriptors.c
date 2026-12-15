// SPDX-License-Identifier: GPL-3.0-or-later
#include "arm_probe.h"
#define range(first,last,flags) call(436,first,last,flags)
#define flag(fd) call(25,fd,1,0)
#define dup(fd) call(23,fd,0,0)
#define assign(old,fd) call(24,old,fd,0)
#define UNSHARE 2
#define CLOEXEC 4
#define END 0xffffffffu

static int query(void){
    long a=call(56,-100,"sample",0),b=call(56,-100,"sample",0),alias=dup(a);
    check(a>=0 && b>=0 && alias>=0);
    check(call(25,a,1027,a)==1 && call(25,alias,1027,a)==1 && !call(25,a,1027,b));
    check(call(25,a,1027,-1)==-9 && call(25,-1,1027,a)==-9);
    check(assign(b,alias)==alias && !call(25,a,1027,alias) && call(25,b,1027,alias)==1);
    closefd(alias);
    check(call(25,b,1027,alias)==-9);
    long path=call(56,-100,"sample",0x200000);
    check(path>=0 && call(25,path,1027,dup(path))==1);
    return 0;
}
static int bounds(void) {
    check(dup(0)==3 && assign(0,7)==7 && assign(0,9)==9);
    check(range(5,4,UNSHARE)==-22 && range(3,END,7)==-22);
    check(range(3,3,8)==-22 && range(3,3,1)==-22);
    check(range(END,END,0)==0 && flag(3)==0);
    check(range(4,8,CLOEXEC)==0 && flag(7)==1 && flag(9)==0);
    check(range(5,7,0)==0 && flag(7)==-9 && flag(3)==0);
    check(range(9,END,UNSHARE|CLOEXEC)==0 && flag(9)==1);
    check(range(3,END,UNSHARE)==0 && flag(3)==-9 && flag(9)==-9);
    check(dup(0)==3);
    return 0;
}

static int process(int exec, char **env) {
    check(dup(0)==3 && dup(1)==4 && dup(2)==5);
    long pid=call(220,17,0,0);
    check(pid>=0);
    if (!pid) {
        check(range(4,4,CLOEXEC|UNSHARE)==0 && flag(4)==1);
        if (exec) {
            char *argv[]={"/bin/probe","verify",0};
            check(call(221,"/missing",argv,env)==-2 && flag(4)==1);
            call(221,argv[0],argv,env);
            return 225;
        }
        check(range(3,4,0)==0 && flag(3)==-9 && flag(4)==-9 && flag(5)==0);
        return 0;
    }
    check(reap(pid) && !flag(3) && !flag(4) && !flag(5));
    return 0;
}

static char stack[16384] __attribute__((aligned(16)));
static volatile int joined;
static char mode;
static int gate[2], done[2];
static int subtask(void) {
    char byte;
    check(call(63,gate[0],&byte,1)==1);
    if (mode=='l') {
        // The sibling has closed its copy. Exiting this task must drop
        // the last writer and wake its blocked read.
        check(flag(9)==0);
        return 0;
    }
    if (mode=='p') {
        // Sibling is blocked in O_TRUNC. Our copy must not inherit its
        // reservation. Use the same number for an unrelated descriptor.
        check(!later());
        check(assign(0,7)==-16);
        check(range(7,7,CLOEXEC|UNSHARE)==0 && dup(1)==7);
        check(call(63,gate[0],&byte,1)==1 && flag(7)==0);
        check(call(62,7,0,1)==-29);
        return 0;
    }
    if (mode=='s') {
        check(range(9,8,UNSHARE)==-22 && range(8,9,UNSHARE|1)==-22);
        check(range(8,9,0)==0);
    } else {
        check(range(8,8,UNSHARE|CLOEXEC)==0 && flag(8)==1 && !flag(9));
        check(call(63,8,&byte,1)==1 && byte=='A');
        check(range(9,END,0)==0 && flag(9)==-9);
        check(range(END,END,UNSHARE)==0);
    }
    check(call(64,done[1],"y",1)==1);
    check(call(63,gate[0],&byte,1)==1);
    if (mode!='s') {
        check(flag(8)==1 && flag(9)==-9);
        check(call(62,8,0,1)==2);
    }
    return 0;
}

extern long spawn(word flags,void *top,word ptid,word tls,volatile int *ctid);
asm(".global spawn\nspawn:\n mov x8,#220\n svc 0\n cbz x0,peer\n ret\n");
__attribute__((used,noreturn)) static void peer(void) {
    int result=subtask();
    if (result) call(94,result,0,0);
    call(93,0,0,0);
    __builtin_unreachable();
}

static int threads(char key) {
    char byte;
    mode=key;
    check(call(59,gate,0,0)==0 && call(59,done,0,0)==0);
    if (key=='l') {
        int p[2];
        check(dup(0)==7 && call(59,p,0,0)==0 && p[1]==9);
        joined=1;
        check(spawn(0x210f00,stack+sizeof stack,0,0,&joined)>0);
        check(range(9,END,UNSHARE)==0 && flag(9)==-9);
        check(call(64,gate[1],"x",1)==1);
        check(call(63,p[0],&byte,1)==0);
        return 0;
    }
    if (key=='p') {
        check(four(56,-100,"tmp/reserve",0x42,0600)==7);
        closefd(7);
    } else {
        check(call(56,-100,"sample",0)==7);
    }
    for (int i=0;i<(key=='r' ? 24 : 1);i++) {
        if (key!='p') {
            check(call(62,7,0,0)==0);
            check(assign(7,8)==8 && assign(7,9)==9);
        }
        joined=1;
        check(spawn(0x210f00,stack+sizeof stack,0,0,&joined)>0);
        check(call(64,gate[1],"x",1)==1);
        if (key=='p') {
            check(four(56,-100,"tmp/reserve",0x202,0600)==7);
            check(flag(7)==0 && call(62,7,0,1)==0);
        } else {
            check(call(63,done[0],&byte,1)==1);
            if (key=='s') {
                check(flag(8)==-9 && flag(9)==-9);
            } else {
                check(!flag(8) && !flag(9));
                check(call(62,7,0,1)==1 && call(63,9,&byte,1)==1 && byte=='A');
                check(range(8,8,0)==0);
            }
        }
        check(call(64,gate[1],"x",1)==1);
        for (int j=0;j<100 && joined;j++) check(!later());
        check(!joined);
    }
    return 0;
}

int main(int argc,char **argv,char **env) {
    check(argc==2);
    switch(argv[1][0]) {
        case 'q': return query();
        case 'b': return bounds();
        case 'e': return process(1,env);
        case 'v': check(!flag(3) && flag(4)==-9 && !flag(5)); return 0;
        case 'f': return process(0,env);
        case 's': case 'r': case 'p': case 'l': return threads(argv[1][0]);
        default: return 226;
    }
}
