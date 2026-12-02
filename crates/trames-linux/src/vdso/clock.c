// SPDX-License-Identifier: GPL-3.0-or-later
// Freestanding guest code. A failed/expired snapshot uses the original syscall.
typedef unsigned long u64;
struct stamp { u64 sec, ns; };
static __attribute__((always_inline)) inline const u64 *data_page(void) {
    const u64 *p;__asm__("adr %0,vdso_data":"=r"(p));return p;
}
static __attribute__((always_inline)) inline long call(long n, long a, long b) {
    register long x0 __asm__("x0")=a, x1 __asm__("x1")=b, x8 __asm__("x8")=n;
    __asm__ volatile("svc #0":"+r"(x0):"r"(x1),"r"(x8):"memory","cc");return x0;
}
static __attribute__((always_inline)) inline int read_clock(unsigned id, struct stamp *out) {
    const u64 *vdso_data=data_page();
    unsigned field;
    switch(id) {case 0:case 5:field=6;break;case 1:case 4:case 6:field=4;break;case 7:field=8;break;default:return 0;}
    u64 seq=__atomic_load_n(vdso_data,__ATOMIC_ACQUIRE);
    if(seq&1)return 0;
    // Awake-only backends cannot detect a long suspend from this counter.
    // Keep wall/boottime live through the original worker on those backends.
    if((field==6 || field==8) && !__atomic_load_n(vdso_data+1,__ATOMIC_RELAXED))return 0;
    u64 frequency=__atomic_load_n(vdso_data+2,__ATOMIC_RELAXED);
    if(!frequency)return 0;
    u64 ticks;__asm__ volatile("isb; mrs %0,cntvct_el0":"=r"(ticks)::"memory");
    u64 origin=__atomic_load_n(vdso_data+3,__ATOMIC_RELAXED);
    // Bound stale wall/suspend calibration without a timer or polling actor.
    if(ticks<origin || ticks-origin>frequency/4)return 0;
    u64 sec=__atomic_load_n(vdso_data+field,__ATOMIC_RELAXED);
    u64 ns=__atomic_load_n(vdso_data+field+1,__ATOMIC_RELAXED);
    __atomic_thread_fence(__ATOMIC_ACQUIRE);
    if(seq!=__atomic_load_n(vdso_data,__ATOMIC_RELAXED))return 0;
    ns+=(ticks-origin)*1000000000UL/frequency;
    sec+=ns/1000000000UL;ns%=1000000000UL;
    out->sec=sec;out->ns=ns;return 1;
}
long __kernel_clock_gettime(int id, struct stamp *out) {
    struct stamp value;
    if(!read_clock((unsigned)id,&value))return call(113,id,(long)out);
    *out=value;return 0;
}
long __kernel_clock_getres(int id, struct stamp *out) {
    if((unsigned)id>9)return call(114,id,(long)out);
    if(out){out->sec=0;out->ns=1;}return 0;
}
long __kernel_gettimeofday(struct stamp *out, void *timezone) {
    struct stamp value;
    if(timezone || (out && !read_clock(0,&value)))return call(169,(long)out,(long)timezone);
    if(out){out->sec=value.sec;out->ns=value.ns/1000;}return 0;
}
