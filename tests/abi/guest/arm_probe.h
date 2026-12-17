// SPDX-License-Identifier: GPL-3.0-or-later
typedef unsigned long word;
#ifdef __x86_64__
#include "amd64_probe.h"
#else
static inline long svc(long n, word a, word b, word c, word d, word e, word f) {
    register word x0 asm("x0") = a, x1 asm("x1") = b, x2 asm("x2") = c;
    register word x3 asm("x3") = d, x4 asm("x4") = e, x5 asm("x5") = f, x8 asm("x8") = n;
    asm volatile("svc 0" : "+r"(x0) : "r"(x1), "r"(x2), "r"(x3), "r"(x4), "r"(x5), "r"(x8) : "memory", "cc");
    return x0;
}
#endif
#define call(n,a,b,c) svc(n,(word)(a),(word)(b),(word)(c),0,0,0)
#define four(n,a,b,c,d) svc(n,(word)(a),(word)(b),(word)(c),(word)(d),0,0)
#define six(n,a,b,c,d,e,f) svc(n,(word)(a),(word)(b),(word)(c),(word)(d),(word)(e),(word)(f))
#define check(c) do { if (!(c)) return (__LINE__%250)+1; } while (0)
#define closefd(n) check(call(57,n,0,0)==0)
#define ctl(ep,op,fd,ev) four(21,ep,op,fd,ev)
#define wait(ep,ev,n,ms) six(22,ep,ev,n,ms,0,8)
#define NB 0x800
#define CE 0x80000
struct event { unsigned mask; word data; }
#ifdef __x86_64__
    __attribute__((packed))
#endif
;
struct duration { long sec, sub; };
struct vector { void *at; word len; };
struct pollfd { int fd; short events,ready; };
static int reap(long child){
    int status=-1;
    return child>0 && call(260,child,&status,0)==child && status==0;
}
static int later(void){
    struct duration d={0,10000000};
    return call(101,&d,0,0);
}

#ifndef __x86_64__
asm(".global _start\n_start:\n"
    "mov x5,x0\n mov x6,sp\n ldr x1,[sp]\n add x2,sp,#8\n mov x3,#0\n mov x4,#0\n"
    "adr x0,main\n bl __libc_start_main\n brk #0\n");
#endif
