// SPDX-License-Identifier: GPL-3.0-or-later
// Resource effects use native LP64 libc records. Privileged guest-only cases
// never execute as host syscalls; native mode uses only private temporary data.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <mqueue.h>
#include <sched.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/msg.h>
#include <sys/resource.h>
#include <sys/sem.h>
#include <sys/shm.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/times.h>
#include <sys/uio.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static void put32(unsigned char *p, uint32_t value) { memcpy(p,&value,4); }
static void put64(unsigned char *p, uint64_t value) { memcpy(p,&value,8); }
static unsigned char seen[463];
static int guest;
static void fail(const char *expr, int line) {
    fprintf(stderr, "line %d: %s: errno=%d (%s)\n", line, expr, errno, strerror(errno));
    exit(1);
}
#define CHECK(x) do { if (!(x)) fail(#x, __LINE__); } while (0)
static long invoke(long n, unsigned long a, unsigned long b, unsigned long c,
                   unsigned long d, unsigned long e, unsigned long f) {
    seen[n] = 1;
    errno = 0;
    return syscall(n, a, b, c, d, e, f);
}
#define S(n,a,b,c,d,e,f) invoke(n,(unsigned long)(a),(unsigned long)(b),(unsigned long)(c),(unsigned long)(d),(unsigned long)(e),(unsigned long)(f))
#define ERR(expr,code) do { CHECK((expr)==-1); CHECK(errno==(code)); } while (0)
static void files(int fd, const char *path) {
    uint64_t how[3] = {O_RDONLY,0,0};
    int opened=S(437,AT_FDCWD,path,how,sizeof how,0,0); CHECK(opened>=0); close(opened);
    how[0]=O_DIRECTORY; ERR(S(437,AT_FDCWD,path,how,sizeof how,0,0),ENOTDIR);
    char a[]="ab", b[]="cd", out[5]={0};
    struct iovec v[2]={{a,2},{b,2}};
    CHECK(S(296,fd,v,2,4,0,0)==4); CHECK(lseek(fd,0,SEEK_CUR)==0);
    struct iovec r={out,4}; CHECK(S(295,fd,&r,1,4,0,0)==4); CHECK(!memcmp(out,"abcd",4));
    CHECK(S(328,fd,v,2,8,0,0)==4);
    CHECK(S(327,fd,&r,1,8,0,0)==4); CHECK(!memcmp(out,"abcd",4));
    CHECK(S(221,fd,0,12,POSIX_FADV_NORMAL,0,0)==0);
    CHECK(S(187,fd,0,12,0,0,0)==0);
    CHECK(S(277,fd,0,12,0,0,0)==0);
    CHECK(S(306,fd,0,0,0,0,0)==0);
    // sync is guest-only: do not flush the shared host's filesystems.
    if(guest) CHECK(S(162,0,0,0,0,0,0)==0);
}
static void ipc(void) {
    int sh=S(29,IPC_PRIVATE,4096,IPC_CREAT|0600,0,0,0); CHECK(sh>=0);
    char *p=(char *)S(30,sh,0,0,0,0,0); CHECK(p!=(void *)-1); strcpy(p,"shared");
    struct shmid_ds sd; memset(&sd,0,sizeof sd);
    CHECK(S(31,sh,IPC_STAT,&sd,0,0,0)==0); CHECK(sd.shm_segsz==4096 && sd.shm_nattch==1);
    CHECK(S(67,p,0,0,0,0,0)==0); CHECK(S(31,sh,IPC_RMID,0,0,0,0)==0);
    int sem=S(64,IPC_PRIVATE,3,IPC_CREAT|0600,0,0,0); CHECK(sem>=0);
    struct semid_ds ds; memset(&ds,0,sizeof ds);
    CHECK(S(66,sem,0,IPC_STAT,&ds,0,0)==0); CHECK(ds.sem_nsems==3);
    ds.sem_perm.mode=0640; CHECK(S(66,sem,0,IPC_SET,&ds,0,0)==0);
    CHECK(S(66,sem,0,SETVAL,1,0,0)==0);
    struct sembuf op={0,-1,0}; CHECK(S(65,sem,&op,1,0,0,0)==0);
    op.sem_op=0; struct timespec zero={0,0}; CHECK(S(220,sem,&op,1,&zero,0,0)==0);
    CHECK(S(66,sem,0,IPC_RMID,0,0,0)==0);
    int msg=S(68,IPC_PRIVATE,IPC_CREAT|0600,0,0,0,0); CHECK(msg>=0);
    struct { long type; char data[8]; } in={2,"payload"}, out={0};
    CHECK(S(69,msg,&in,8,0,0,0)==0);
    struct msqid_ds md; CHECK(S(71,msg,IPC_STAT,&md,0,0,0)==0); CHECK(md.msg_qnum==1);
    CHECK(S(70,msg,&out,8,2,0,0)==8); CHECK(out.type==2 && !memcmp(out.data,in.data,8));
    CHECK(S(71,msg,IPC_RMID,0,0,0,0)==0);
    char name[64]; snprintf(name,sizeof name,"trames-%ld",(long)getpid());
    struct mq_attr attr={.mq_maxmsg=4,.mq_msgsize=16}, actual;
    int mq=S(240,name,O_CREAT|O_EXCL|O_RDWR,0600,&attr,0,0); CHECK(mq>=0);
    CHECK(S(242,mq,"queue",6,3,0,0)==0);
    unsigned priority=0; char buf[16]; CHECK(S(243,mq,buf,16,&priority,0,0)==6);
    CHECK(priority==3 && !strcmp(buf,"queue"));
    CHECK(S(245,mq,0,&actual,0,0,0)==0); CHECK(actual.mq_maxmsg==4 && actual.mq_msgsize==16);
    CHECK(S(241,name,0,0,0,0,0)==0); close(mq);
}
static void aio(int fd) {
    uint64_t context=0;
    CHECK(S(206,8,&context,0,0,0,0)==0 && context);
    struct iocb { uint64_t data; uint32_t key, rw; uint16_t op; int16_t priority; uint32_t fd;
                  uint64_t buf, nbytes; int64_t offset; uint64_t reserved; uint32_t flags, eventfd; } cb={0};
    struct event { uint64_t data,obj; int64_t res,res2; } ev={0};
    _Static_assert(sizeof cb==64,"iocb");
    char bytes[]="aio"; cb.data=123; cb.op=1; cb.fd=fd; cb.buf=(uintptr_t)bytes; cb.nbytes=3; cb.offset=16;
    struct iocb *list[]={&cb}; CHECK(S(209,context,1,list,0,0,0)==1);
    struct timespec limit={2,0}; CHECK(S(208,context,1,1,&ev,&limit,0)==1);
    CHECK(ev.data==123 && ev.obj==(uintptr_t)&cb && ev.res==3);
    struct timespec zero={0,0}; CHECK(S(333,context,0,1,&ev,&zero,0)==0);
    ERR(S(210,context,&cb,&ev,0,0,0),EINVAL);
    CHECK(S(207,context,0,0,0,0,0)==0);
}
static void scheduling(void) {
    struct tms t; CHECK(S(100,&t,0,0,0,0,0)>=0);
    long nice=S(140,PRIO_PROCESS,0,0,0,0,0); CHECK(nice>0); CHECK(S(141,PRIO_PROCESS,0,20-nice,0,0,0)==0);
    struct sched_param param={0}; CHECK(S(142,0,&param,0,0,0,0)==0);
    CHECK(S(143,0,&param,0,0,0,0)==0 && param.sched_priority==0);
    CHECK(S(144,0,SCHED_OTHER,&param,0,0,0)==0); CHECK(S(145,0,0,0,0,0,0)==SCHED_OTHER);
    CHECK(S(146,SCHED_OTHER,0,0,0,0,0)==0); CHECK(S(147,SCHED_OTHER,0,0,0,0,0)==0);
    struct timespec interval; CHECK(S(148,0,&interval,0,0,0,0)==0);
    long priority=S(252,1,0,0,0,0,0); CHECK(priority>=0); CHECK(S(251,1,0,priority,0,0,0)==0);
    struct { uint32_t size,policy; uint64_t flags; int32_t nice; uint32_t priority;
             uint64_t runtime,deadline,period; uint32_t min,max; } attr={.size=56};
    CHECK(S(315,0,&attr,sizeof attr,0,0,0)==0 && attr.policy==SCHED_OTHER);
    CHECK(S(314,0,&attr,0,0,0,0)==0);
}
static void memory_ops(void) {
    char source[]="local", dest[6]={0}; struct iovec l={dest,6}, r={source,6};
    CHECK(S(310,getpid(),&l,1,&r,1,0)==6 && !strcmp(dest,source));
    strcpy(dest,"other"); CHECK(S(311,getpid(),&l,1,&r,1,0)==6 && !strcmp(source,"other"));
    void *p=mmap(0,4096,PROT_READ|PROT_WRITE,MAP_PRIVATE|MAP_ANONYMOUS,-1,0); CHECK(p!=MAP_FAILED);
    CHECK(S(325,p,4096,1,0,0,0)==0); CHECK(munlock(p,4096)==0);
    if(guest) {
        unsigned long mask=1; int mode=-1;
        CHECK(S(238,0,0,0,0,0,0)==0);
        CHECK(S(239,&mode,&mask,2,0,0,0)==0 && mode==0);
        mask=1; CHECK(S(237,p,4096,2,&mask,2,0)==0);
        CHECK(S(450,p,4096,0,0,0,0)==0);
        int uffd=S(323,1|O_CLOEXEC|O_NONBLOCK,0,0,0,0,0); CHECK(uffd>=0); close(uffd);
        int pidfd=syscall(434,getpid(),0); CHECK(pidfd>=0); ERR(S(448,pidfd,0,0,0,0,0),EINVAL); close(pidfd);
    }
    CHECK(munmap(p,4096)==0);
}
static void namespaces(void) {
    int self=open("/proc/self/ns/mnt",O_RDONLY); CHECK(self>=0);
    CHECK(S(308,self,0,0,0,0,0)==0); close(self);
    CHECK(mkdir("/shared-mount",0700)==0);
    int ctx=S(430,"tmpfs",0,0,0,0,0); CHECK(ctx>=0);
    CHECK(S(431,ctx,6,0,0,0,0)==0);
    int mountfd=S(432,ctx,0,0,0,0,0); CHECK(mountfd>=0); close(ctx);
    CHECK(S(429,mountfd,"",AT_FDCWD,"/shared-mount",4,0)==0); close(mountfd);
    int tree=S(428,AT_FDCWD,"/shared-mount",1,0,0,0); CHECK(tree>=0); close(tree);
    int pick=S(433,AT_FDCWD,"/shared-mount",0,0,0,0); CHECK(pick>=0); close(pick);
    uint64_t attr[4]={1,0,0,0}; CHECK(S(442,AT_FDCWD,"/shared-mount",0,attr,sizeof attr,0)==0);
    ERR(open("/shared-mount/readonly",O_CREAT|O_WRONLY,0600),EROFS);
    struct { uint32_t size,spare; uint64_t id,param,ns; } req={.size=32,.id=UINT64_MAX};
    uint64_t ids[16]; long count=S(458,&req,ids,16,0,0,0); CHECK(count>0);
    req.id=ids[0]; unsigned char stat[512]; CHECK(S(457,&req,stat,sizeof stat,0,0,0)==0);
    ERR(S(155,"/nonexistent","/nonexistent/old",0,0,0,0),ENOENT);
    CHECK(S(161,"/",0,0,0,0,0)==0);
}
static void security(void) {
    CHECK(S(103,10,0,0,0,0,0)>=0);
    CHECK(S(250,0,-3,1,0,0,0)>0);
    unsigned char perf[128]={0}; put32(perf,1); put32(perf+4,sizeof perf);
    put64(perf+8,1); int event=S(298,perf,0,-1,-1,0,0); CHECK(event>=0);
    uint64_t value; CHECK(read(event,&value,8)==8); close(event);
    struct { uint8_t op,regs; int16_t off; int32_t imm; } code[2]={{0xb7,0,0,1},{0x95,0,0,0}};
    unsigned char bpf[72]={0}; put32(bpf,15); put32(bpf+4,2);
    put64(bpf+8,(uintptr_t)code); put64(bpf+16,(uintptr_t)"GPL");
    int prog=S(321,5,bpf,sizeof bpf,0,0,0); CHECK(prog>=0); close(prog);
    // Landlock is irreversible for this test process, so install it last.
    uint64_t handled=1<<2; int rules=S(444,&handled,sizeof handled,0,0,0,0); CHECK(rules>=0);
    int root=open("/",O_PATH); CHECK(root>=0);
    struct __attribute__((packed)) { uint64_t allowed; int32_t parent; } rule={handled,root};
    CHECK(S(445,rules,1,&rule,0,0,0)==0); close(root);
    CHECK(syscall(SYS_prctl,38,1,0,0,0)==0);
    CHECK(S(446,rules,0,0,0,0,0)==0); close(rules);
}
int main(int argc,char **argv) {
    guest=argc>1 && !strcmp(argv[1],"guest");
    if(guest) CHECK(mkdir("/tmp",0700)==0 || errno==EEXIST);
    char path[80]; snprintf(path,sizeof path,guest?"/tmp/trames-shared-%ld":"/dev/shm/trames-shared-%ld",(long)getpid());
    int fd=open(path,O_CREAT|O_EXCL|O_RDWR,0600); CHECK(fd>=0);
    files(fd,path); puts("files ok"); ipc(); puts("ipc ok"); aio(fd); puts("aio ok");
    scheduling(); puts("scheduling ok"); memory_ops(); puts("memory ok");
    close(fd); CHECK(unlink(path)==0);
    if(guest) { namespaces(); puts("namespaces ok"); security(); puts("security ok"); }
    const int expected[]={29,30,31,64,65,66,67,68,69,70,71,100,103,140,141,142,143,144,145,146,147,148,155,161,162,187,206,207,208,209,210,220,221,237,238,239,240,241,242,243,245,250,251,252,277,295,296,298,306,308,310,311,314,315,321,323,325,327,328,333,428,429,430,431,432,433,437,442,444,445,446,448,450,457,458};
    int hit=0; for(unsigned i=0;i<sizeof expected/sizeof expected[0];i++) {
        if(seen[expected[i]]) hit++; else if(guest) { fprintf(stderr,"missing syscall %d\n",expected[i]); return 1; }
    }
    printf("shared-syscalls: %d/75 entries exercised (%s)\n",hit,guest?"guest":"native subset");
    return 0;
}
