// SPDX-License-Identifier: GPL-3.0-or-later
// Freestanding LP64 guest operations; no host libc or mutable code mapping.
typedef unsigned long u64;
typedef unsigned int u32;
#if defined(__x86_64__)
#define VDSO_CLOCK_GETTIME __vdso_clock_gettime
#define VDSO_CLOCK_GETRES __vdso_clock_getres
#define VDSO_GETTIMEOFDAY __vdso_gettimeofday
#define VDSO_GETRANDOM __vdso_getrandom
#define NR_CLOCK_GETTIME 228
#define NR_CLOCK_GETRES 229
#define NR_GETTIMEOFDAY 96
#define NR_GETRANDOM 318
#define NR_MADVISE 28
static __attribute__((always_inline)) inline const u64 *data_page(void) {
    const u64 *p; __asm__("lea vdso_data(%%rip),%0":"=r"(p)); return p;
}
static __attribute__((always_inline)) inline u64 counter(void) {
    u32 low, high;
    __asm__ volatile("lfence; rdtsc; lfence":"=a"(low),"=d"(high)::"memory");
    return (u64)high<<32 | low;
}
static __attribute__((always_inline)) inline long call3(long n,long a,long b,long c) {
    __asm__ volatile("syscall":"+a"(n):"D"(a),"S"(b),"d"(c):"rcx","r11","memory","cc");
    return n;
}
#else
#define VDSO_CLOCK_GETTIME __kernel_clock_gettime
#define VDSO_CLOCK_GETRES __kernel_clock_getres
#define VDSO_GETTIMEOFDAY __kernel_gettimeofday
#define VDSO_GETRANDOM __kernel_getrandom
#define NR_CLOCK_GETTIME 113
#define NR_CLOCK_GETRES 114
#define NR_GETTIMEOFDAY 169
#define NR_GETRANDOM 278
#define NR_MADVISE 233
static __attribute__((always_inline)) inline const u64 *data_page(void) {
    const u64 *p; __asm__("adr %0,vdso_data":"=r"(p)); return p;
}
static __attribute__((always_inline)) inline u64 counter(void) {
    u64 ticks; __asm__ volatile("isb; mrs %0,cntvct_el0":"=r"(ticks)::"memory"); return ticks;
}
static __attribute__((always_inline)) inline long call3(long n,long a,long b,long c) {
    register long x0 __asm__("x0")=a,x1 __asm__("x1")=b,x2 __asm__("x2")=c,x8 __asm__("x8")=n;
    __asm__ volatile("svc #0":"+r"(x0):"r"(x1),"r"(x2),"r"(x8):"memory","cc"); return x0;
}
#endif
static __attribute__((always_inline)) inline long call(long n,long a,long b) {
    return call3(n,a,b,0);
}
