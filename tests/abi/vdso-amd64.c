// SPDX-License-Identifier: GPL-3.0-or-later
// Static LP64 guest acceptance: resolve the live ELF, exercise real entrypoints,
// deny fallback syscalls to prove fast returns, and check fork/slot semantics.
typedef unsigned long u64;
typedef unsigned int u32;
static long sc(long n,long a,long b,long c,long d,long e,long f) {
 register long r10 __asm__("r10")=d,r8 __asm__("r8")=e,r9 __asm__("r9")=f;
 __asm__ volatile("syscall":"+a"(n):"D"(a),"S"(b),"d"(c),"r"(r10),"r"(r8),"r"(r9):"rcx","r11","memory","cc");return n;
}
struct stamp { long sec,ns; };
struct params { u32 size,prot,flags,reserved[13]; };
struct insn { unsigned short code; unsigned char jt,jf; u32 k; };
struct program { unsigned short len; struct insn *filter; };
static long (*gettime)(int,struct stamp*);
static long (*getres)(int,struct stamp*);
static long (*gettv)(struct stamp*,void*);
static long (*vdtime)(long*);
static long (*getcpu)(u32*,u32*,void*);
static long (*random_bytes)(void*,u64,u32,void*,u64);
static struct params params;
static int equal(const char*a,const char*b){while(*a&&*a==*b){a++;b++;}return *a==*b;}
static char *num(char*p,u64 x){char b[24];unsigned n=0;do{b[n++]='0'+x%10;x/=10;}while(x);while(n)*p++=b[--n];return p;}
static void emit(const char*s,u64 value){char b[160],*p=b;while(*s)*p++=*s++;*p++=',';p=num(p,value);*p++='\n';sc(1,1,(long)b,p-b,0,0,0);}
static u64 ns(struct stamp a){return (u64)a.sec*1000000000UL+a.ns;}
static u64 now(void){struct stamp t;sc(228,1,(long)&t,0,0,0,0);return ns(t);}
static void *state(void){long p=sc(9,0,4096,params.prot,params.flags,-1,0);return p<0?(void*)0:(void*)p;}
static int wait_ok(long child){int status=0;long got=sc(61,child,(long)&status,0,0,0,0);if(status)emit("child_status",status);return got==child && status==0;}
static void finish(int code){sc(60,code,0,0,0,0,0);__builtin_unreachable();}
static int deny_proof(int wall){
 void *opaque=state();unsigned char bytes[32];struct stamp t;u32 cpu,node;
 if(!opaque||random_bytes(bytes,16,0,opaque,params.size)!=16||gettime(1,&t)||getcpu(&cpu,&node,0))return 30;
 struct insn bpf[]={{0x20,0,0,0},{0x15,0,1,228},{0x06,0,0,0x50000|77},{0x15,0,1,309},{0x06,0,0,0x50000|77},{0x15,0,1,318},{0x06,0,0,0x50000|77},{0x15,0,1,96},{0x06,0,0,0x50000|77},{0x15,0,1,201},{0x06,0,0,0x50000|77},{0x06,0,0,0x7fff0000}};
 struct program prog={sizeof(bpf)/sizeof(*bpf),bpf};
 if(sc(157,38,1,0,0,0,0)||sc(317,1,0,(long)&prog,0,0,0))return 31;
 if(sc(228,1,(long)&t,0,0,0,0)!=-77||sc(309,(long)&cpu,(long)&node,0,0,0,0)!=-77||sc(318,(long)bytes,16,0,0,0,0)!=-77)return 32;
 if(sc(96,(long)&t,0,0,0,0,0)!=-77||sc(201,0,0,0,0,0,0)!=-77)return 45;
 for(unsigned i=0;i<10000;i++){
  if(gettime(1,&t)||getcpu(&cpu,&node,0))return 33;
  if(wall && (gettime(0,&t)||gettime(5,&t)||gettime(6,&t)||gettv(&t,0)||vdtime(0)<0))return 46;
 }
 for(unsigned i=0;i<8;i++)if(random_bytes(bytes,16,0,opaque,params.size)!=16)return 34;
 return 0;
}
int vdso_main(u64 *stack) {
 u64 argc=*stack++;stack+=argc+1;while(*stack)stack++;stack++;
 unsigned char *base=0;for(;stack[0];stack+=2)if(stack[0]==33)base=(void*)stack[1];if(!base)return 1;
 u64 phoff=*(u64*)(base+32);unsigned phsize=*(unsigned short*)(base+54),phnum=*(unsigned short*)(base+56);
 u64 *dynamic=0;for(unsigned i=0;i<phnum;i++){unsigned char*p=base+phoff+i*phsize;if(*(u32*)p==2)dynamic=(void*)(base+*(u64*)(p+16));}if(!dynamic)return 2;
 char *strings=0;unsigned char *symbols=0;unsigned count=0;
 for(u64*p=dynamic;p[0];p+=2){if(p[0]==5)strings=(void*)(base+p[1]);if(p[0]==6)symbols=base+p[1];if(p[0]==4)count=((u32*)(base+p[1]))[1];}
 const char *names[]={"clock_gettime","clock_getres","gettimeofday","time","getcpu","getrandom"};void *entry[6]={0};unsigned found=0;
 for(unsigned i=1;i<count;i++){unsigned char *s=symbols+24*i;char *name=strings+*(u32*)s;for(unsigned j=0;j<6;j++){
  const char *plain=name;if(name[0]=='_'&&name[1]=='_'&&name[2]=='v'&&name[3]=='d'&&name[4]=='s'&&name[5]=='o'&&name[6]=='_')plain=name+7;
  if(equal(plain,names[j])){void *address=base+*(u64*)(s+8);if(entry[j]&&entry[j]!=address)return 3;entry[j]=address;found++;}
 }}
 if(found!=12)return 4;
 gettime=entry[0];getres=entry[1];gettv=entry[2];vdtime=entry[3];getcpu=entry[4];random_bytes=entry[5];emit("exports",found);
 struct stamp a,b,t;for(int id=0;id<=9;id++){long raw=sc(229,id,(long)&a,0,0,0,0),fast=getres(id,&b);if(raw!=fast||(!raw&&(a.sec!=b.sec||a.ns!=b.ns)))return 5;}
 if(getres(-1,&t)!=-22||gettime(-1,&t)!=-22||getres(1,0))return 6;
 for(unsigned i=0;i<2000;i++){sc(228,1,(long)&a,0,0,0,0);if(gettime(1,&t))return 7;sc(228,1,(long)&b,0,0,0,0);if(ns(t)+10000<ns(a)||ns(t)>ns(b)+10000)return 8;}
 if(gettv(&a,0)||gettv(0,0))return 9;long wall=vdtime(0),wallout=0;if(wall<0||vdtime(&wallout)<0||wallout<wall||wallout-wall>1)return 10;
 if(random_bytes(0,0,0,&params,~0UL)||!params.size||params.size>4096||params.prot!=3)return 11;
 for(unsigned i=0;i<13;i++)if(params.reserved[i])return 12;
 void *opaque=state();unsigned char bytes[32],previous[32]={0};if(!opaque)return 13;
 for(unsigned i=0;i<32;i++){if(random_bytes(bytes,32,0,opaque,params.size)!=32)return 14;unsigned difference=0;for(unsigned j=0;j<32;j++)difference|=bytes[j]^previous[j];if(i&&!difference)return 15;for(unsigned j=0;j<32;j++)previous[j]=bytes[j];}
 if(random_bytes(bytes,16,8,opaque,params.size)!=-22)return 16;
 int pipes[2];if(sc(22,(long)pipes,0,0,0,0,0))return 17;
 long child=sc(57,0,0,0,0,0,0);if(child<0)return 18;
 if(!child){sc(3,pipes[0],0,0,0,0,0);if(random_bytes(bytes,32,0,opaque,params.size)!=32)finish(19);finish(sc(1,pipes[1],(long)bytes,32,0,0,0)==32?0:20);}
 sc(3,pipes[1],0,0,0,0,0);if(random_bytes(previous,32,0,opaque,params.size)!=32||sc(0,pipes[0],(long)bytes,32,0,0,0)!=32||!wait_ok(child))return 21;
 unsigned difference=0;for(unsigned i=0;i<32;i++)difference|=bytes[i]^previous[i];if(!difference)return 22;sc(3,pipes[0],0,0,0,0,0);emit("fork_entropy_distinct",1);
 for(unsigned i=0;i<20;i++){
  child=sc(57,0,0,0,0,0,0);if(child<0)return 23;
  if(!child){u64 mask=1UL<<i;u32 cpu=99,node=99;if(sc(203,0,8,(long)&mask,0,0,0))finish(24);if(getcpu(&cpu,&node,0)||cpu!=i||node)finish(25);finish(0);}
  if(!wait_ok(child))return 26;
 }emit("runtime_slots",20);
 child=sc(57,0,0,0,0,0,0);if(child<0)return 27;if(!child)finish(deny_proof(*(u64*)(base+4096+8)!=0));if(!wait_ok(child))return 28;emit("denied_syscalls_fast_returns",10000);
 if(*(u64*)(base+4096+8))emit("wall_denied_syscalls_fast_returns",50000);
 // Fork peers retain the same read-only clock publication. One refreshes it
 // while another reads the architectural counter continuously.
 volatile u32 *done=(void*)sc(9,0,4096,3,0x21,-1,0);if((long)done<0)return 39;*done=0;
 child=sc(57,0,0,0,0,0,0);if(child<0)return 40;
 if(!child){for(unsigned i=0;i<300;i++){struct stamp temp;if(sc(228,1,(long)&temp,0,0,0,0)){*done=1;finish(41);}long nap[2]={0,1000000};sc(35,(long)nap,0,0,0,0,0);}*done=1;finish(0);}
 u64 concurrent_last=0,reads=0;while(!*done){if(gettime(1,&t)||ns(t)<concurrent_last)return 42;concurrent_last=ns(t);if(++reads>=100000000)return 44;}
 if(!wait_ok(child)||!reads)return 43;emit("concurrent_refresh_reads",reads);sc(11,(long)done,4096,0,0,0,0);
 u64 started=now();u64 last=0;for(unsigned i=0;i<20000;i++){if(gettime(1,&t)||ns(t)<last)return 35;last=ns(t);}emit("clock_fast_20000_ns",now()-started);
 if(*(u64*)(base+4096+8)){
  started=now();for(unsigned i=0;i<20000;i++)if(gettime(0,&t)||gettv(&a,0))return 47;emit("wall_fast_40000_ns",now()-started);
  sc(228,0,(long)&a,0,0,0,0);if(gettv(&t,0))return 48;sc(228,0,(long)&b,0,0,0,0);
  u64 tv=(u64)t.sec*1000000000UL+t.ns*1000;if(tv+20000<ns(a)||tv>ns(b)+20000)return 49;
 }
 started=now();for(unsigned i=0;i<1000;i++)if(sc(228,1,(long)&t,0,0,0,0))return 36;emit("clock_raw_1000_ns",now()-started);
 long delay[2]={0,350000000};sc(35,(long)delay,0,0,0,0,0);sc(228,1,(long)&a,0,0,0,0);if(gettime(1,&t))return 37;sc(228,1,(long)&b,0,0,0,0);if(ns(t)+10000<ns(a)||ns(t)>ns(b)+10000)return 38;emit("expired_snapshot_refresh",1);
 emit("passed",1);return 0;
}
__asm__(".global _start\n_start:\n xorl %ebp,%ebp\n movq %rsp,%rdi\n andq $-16,%rsp\n call vdso_main\n movl %eax,%edi\n movl $60,%eax\n syscall\n ud2\n");
