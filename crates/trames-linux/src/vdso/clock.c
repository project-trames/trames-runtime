// SPDX-License-Identifier: GPL-3.0-or-later
// Freestanding guest code. A failed/expired snapshot uses the original syscall.
#include "abi.h"
struct stamp { u64 sec, ns; };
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
    u64 ticks=counter();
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
long VDSO_CLOCK_GETTIME(int id, struct stamp *out) {
    struct stamp value;
    if(!read_clock((unsigned)id,&value))return call(NR_CLOCK_GETTIME,id,(long)out);
    *out=value;return 0;
}
long VDSO_CLOCK_GETRES(int id, struct stamp *out) {
    if((unsigned)id>9)return call(NR_CLOCK_GETRES,id,(long)out);
    if(out){out->sec=0;out->ns=1;}return 0;
}
long VDSO_GETTIMEOFDAY(struct stamp *out, void *timezone) {
    struct stamp value;
    if(timezone || (out && !read_clock(0,&value)))return call(NR_GETTIMEOFDAY,(long)out,(long)timezone);
    if(out){out->sec=value.sec;out->ns=value.ns/1000;}return 0;
}
#if defined(__x86_64__)
long __vdso_time(long *out) {
    struct stamp value;
    if(!read_clock(0,&value))return call(201,(long)out,0);
    if(out)*out=value.sec;return value.sec;
}
long __vdso_getcpu(u32 *cpu,u32 *node,void *unused) {
    (void)unused;
    if(!(__atomic_load_n(data_page()+11,__ATOMIC_RELAXED)&1))
        return call(309,(long)cpu,(long)node);
    u32 value; unsigned char valid;
    // The backend publishes the Runtime execution-slot index in a DPL3 data
    // descriptor. LSL reads its limit without exposing supervisor GDT bytes.
    __asm__("lsl %2,%0; setz %1":"=r"(value),"=qm"(valid):"r"((unsigned short)0x4b):"cc");
    if(!valid)return call(309,(long)cpu,(long)node);
    if(cpu)*cpu=value;if(node)*node=0;return 0;
}
#endif
