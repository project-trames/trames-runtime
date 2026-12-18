// SPDX-License-Identifier: GPL-3.0-or-later
// Freestanding Linux ABI lifecycle check for FP/SIMD/AVX registers across
// /proc/cpuinfo, page faults (demand/COW/mprotect/file), fork, ptrace and execve.
#include "arm_probe.h"

typedef unsigned char u8;
typedef unsigned int u32;
typedef unsigned long long u64;

struct iovec {
    void *base;
    word len;
};

static int has_token(const char *buf, long n, const char *tok) {
    long tlen = 0;
    while (tok[tlen]) tlen++;
    for (long i = 0; i + tlen <= n; i++) {
        if (i > 0 && buf[i - 1] != ' ' && buf[i - 1] != '\t' && buf[i - 1] != ':')
            continue;
        long j = 0;
        while (j < tlen && buf[i + j] == tok[j]) j++;
        if (j == tlen && (i + tlen == n || buf[i + tlen] == ' ' ||
                          buf[i + tlen] == '\n' || buf[i + tlen] == '\t'))
            return 1;
    }
    return 0;
}

#ifdef __x86_64__
static int detect_avx(void) {
    u32 eax = 1, ebx = 0, ecx = 0, edx = 0;
    asm volatile("cpuid" : "+a"(eax), "=b"(ebx), "+c"(ecx), "=d"(edx));
    if ((ecx & 0x18000000u) != 0x18000000u) return 0;
    u32 xlo = 0, xhi = 0;
    asm volatile("xgetbv" : "=a"(xlo), "=d"(xhi) : "c"(0u));
    return (xlo & 6u) == 6u;
}

static __attribute__((aligned(64))) u8 exec_fp[512];
static __attribute__((aligned(32))) u8 exec_ymm[256];

static __attribute__((noinline)) int check_exec_clean(void) {
    // Capture raw hardware state before any compiler vector use.
    u32 mxcsr = 0;
    int avx = detect_avx();
    if (avx) {
        asm volatile(
            "vextractf128 $1, %%ymm0,   0(%0)\n"
            "vextractf128 $1, %%ymm1,  16(%0)\n"
            "vextractf128 $1, %%ymm2,  32(%0)\n"
            "vextractf128 $1, %%ymm3,  48(%0)\n"
            "vextractf128 $1, %%ymm4,  64(%0)\n"
            "vextractf128 $1, %%ymm5,  80(%0)\n"
            "vextractf128 $1, %%ymm6,  96(%0)\n"
            "vextractf128 $1, %%ymm7, 112(%0)\n"
            "vextractf128 $1, %%ymm8, 128(%0)\n"
            "vextractf128 $1, %%ymm9, 144(%0)\n"
            "vextractf128 $1, %%ymm10, 160(%0)\n"
            "vextractf128 $1, %%ymm11, 176(%0)\n"
            "vextractf128 $1, %%ymm12, 192(%0)\n"
            "vextractf128 $1, %%ymm13, 208(%0)\n"
            "vextractf128 $1, %%ymm14, 224(%0)\n"
            "vextractf128 $1, %%ymm15, 240(%0)\n"
            "vzeroupper\n"
            : : "r"(exec_ymm) : "memory");
    }
    asm volatile("fxsave64 (%1)\nstmxcsr %0\n" : "=m"(mxcsr) : "r"(exec_fp) : "memory");
    check(mxcsr == 0x1f80u);
    for (int i = 160; i < 416; i++) check(exec_fp[i] == 0);
    if (avx) {
        for (int i = 0; i < 256; i++) check(exec_ymm[i] == 0);
    }
    return 0;
}

static __attribute__((noinline)) void load_vec14(u32 lo, u32 hi, int avx) {
    u32 buf[8] = {lo, lo, lo, lo, hi, hi, hi, hi};
    if (avx) {
        asm volatile("vmovdqu (%0), %%ymm14" : : "r"(buf) : "xmm14", "memory");
    } else {
        asm volatile("movdqu (%0), %%xmm14" : : "r"(buf) : "xmm14", "memory");
    }
}

static __attribute__((noinline)) void store_vec14(u32 out[8], int avx) {
    if (avx) {
        asm volatile("vmovdqu %%ymm14, (%0)" : : "r"(out) : "memory");
    } else {
        asm volatile("movdqu %%xmm14, (%0)" : : "r"(out) : "memory");
    }
}

static __attribute__((noinline)) void set_mxcsr(u32 val) {
    asm volatile("ldmxcsr %0" : : "m"(val));
}

static __attribute__((noinline)) u32 get_mxcsr(void) {
    u32 val = 0;
    asm volatile("stmxcsr %0" : "=m"(val));
    return val;
}

static __attribute__((noinline)) void dirty_all_regs(int avx) {
    u32 pat[8] = {
        0x11223344u, 0x55667788u, 0x99aabbccu, 0xddeeff00u,
        0xdeadbeefu, 0xcafebabeu, 0xfeedfaceu, 0xbaadf00du,
    };
    set_mxcsr(0x3f80u);
    if (avx) {
        asm volatile(
            "vmovdqu (%0), %%ymm0\n"  "vmovdqu (%0), %%ymm1\n"
            "vmovdqu (%0), %%ymm2\n"  "vmovdqu (%0), %%ymm3\n"
            "vmovdqu (%0), %%ymm4\n"  "vmovdqu (%0), %%ymm5\n"
            "vmovdqu (%0), %%ymm6\n"  "vmovdqu (%0), %%ymm7\n"
            "vmovdqu (%0), %%ymm8\n"  "vmovdqu (%0), %%ymm9\n"
            "vmovdqu (%0), %%ymm10\n" "vmovdqu (%0), %%ymm11\n"
            "vmovdqu (%0), %%ymm12\n" "vmovdqu (%0), %%ymm13\n"
            "vmovdqu (%0), %%ymm14\n" "vmovdqu (%0), %%ymm15\n"
            : : "r"(pat) : "memory");
    } else {
        asm volatile(
            "movdqu (%0), %%xmm0\n"  "movdqu (%0), %%xmm1\n"
            "movdqu (%0), %%xmm2\n"  "movdqu (%0), %%xmm3\n"
            "movdqu (%0), %%xmm4\n"  "movdqu (%0), %%xmm5\n"
            "movdqu (%0), %%xmm6\n"  "movdqu (%0), %%xmm7\n"
            "movdqu (%0), %%xmm8\n"  "movdqu (%0), %%xmm9\n"
            "movdqu (%0), %%xmm10\n" "movdqu (%0), %%xmm11\n"
            "movdqu (%0), %%xmm12\n" "movdqu (%0), %%xmm13\n"
            "movdqu (%0), %%xmm14\n" "movdqu (%0), %%xmm15\n"
            : : "r"(pat) : "memory");
    }
}

static int check_vec14(u32 lo, u32 hi, int avx) {
    u32 out[8] = {0};
    store_vec14(out, avx);
    for (int i = 0; i < 4; i++) if (out[i] != lo) return 0;
    if (avx) {
        for (int i = 4; i < 8; i++) if (out[i] != hi) return 0;
    }
    return 1;
}

static __attribute__((aligned(64))) u8 xstate_buf[4096];

static int check_ptrace_vec(int avx) {
    long child = four(220, 17, 0, 0, 0); // fork (SIGCHLD)
    check(child >= 0);
    if (child == 0) {
        if (four(117, 0, 0, 0, 0) != 0) call(94, 41, 0, 0); // PTRACE_TRACEME
        load_vec14(0x13579bdfu, 0x2468ace0u, avx);
        set_mxcsr(0x3f80u);
        long me = call(172, 0, 0, 0);
        call(129, me, 19, 0); // SIGSTOP
        // After debugger modifies YMM14_Hi (or XMM14), verify the exact value.
        u32 out[8] = {0};
        store_vec14(out, avx);
        u32 mx = get_mxcsr();
        int ok = (mx == 0x3f80u);
        if (avx) {
            for (int i = 0; i < 4; i++) ok &= (out[i] == 0x13579bdfu);
            for (int i = 4; i < 8; i++) ok &= (out[i] == 0x778899aau);
        } else {
            for (int i = 0; i < 4; i++) ok &= (out[i] == 0x778899aau);
        }
        call(94, ok ? 0 : 42, 0, 0);
    }
    int status = 0;
    check(four(260, child, &status, 0, 0) == child);
    check((status & 0xff) == 0x7f && ((status >> 8) & 0xff) == 19);
    struct iovec iov = {xstate_buf, avx ? sizeof(xstate_buf) : 512};
    word kind = avx ? 0x202u : 2u; // NT_X86_XSTATE : NT_FPREGSET
    check(four(117, 0x4204, child, kind, &iov) == 0); // PTRACE_GETREGSET
    check(avx ? iov.len >= 832 : iov.len == 512);
    // Verify MXCSR and XMM14 (and YMM14_Hi when AVX).
    u32 mx = 0;
    for (int i = 0; i < 4; i++) mx |= (u32)xstate_buf[24 + i] << (8 * i);
    check(mx == 0x3f80u);
    u32 *xmm14 = (u32 *)(xstate_buf + 160 + 14 * 16);
    for (int i = 0; i < 4; i++) check(xmm14[i] == 0x13579bdfu);
    if (avx) {
        u64 bv = 0;
        for (int i = 0; i < 8; i++) bv |= (u64)xstate_buf[512 + i] << (8 * i);
        check((bv & 4u) != 0);
        u32 *ymm14_hi = (u32 *)(xstate_buf + 576 + 14 * 16);
        for (int i = 0; i < 4; i++) check(ymm14_hi[i] == 0x2468ace0u);
        for (int i = 0; i < 4; i++) ymm14_hi[i] = 0x778899aau;
        bv |= 7u;
        for (int i = 0; i < 8; i++) xstate_buf[512 + i] = (u8)(bv >> (8 * i));
    } else {
        for (int i = 0; i < 4; i++) xmm14[i] = 0x778899aau;
    }
    check(four(117, 0x4205, child, kind, &iov) == 0); // PTRACE_SETREGSET
    check(four(117, 7, child, 0, 0) == 0); // PTRACE_CONT
    check(reap(child));
    return 0;
}

#else // __aarch64__
static __attribute__((aligned(16))) u8 exec_q[512];

static __attribute__((noinline)) int check_exec_clean(void) {
    u64 fpcr = 0, fpsr = 0;
    asm volatile(
        "mrs %0, fpcr\n"
        "mrs %1, fpsr\n"
        "stp q0,  q1,  [%2, #0]\n"
        "stp q2,  q3,  [%2, #32]\n"
        "stp q4,  q5,  [%2, #64]\n"
        "stp q6,  q7,  [%2, #96]\n"
        "stp q8,  q9,  [%2, #128]\n"
        "stp q10, q11, [%2, #160]\n"
        "stp q12, q13, [%2, #192]\n"
        "stp q14, q15, [%2, #224]\n"
        "stp q16, q17, [%2, #256]\n"
        "stp q18, q19, [%2, #288]\n"
        "stp q20, q21, [%2, #320]\n"
        "stp q22, q23, [%2, #352]\n"
        "stp q24, q25, [%2, #384]\n"
        "stp q26, q27, [%2, #416]\n"
        "stp q28, q29, [%2, #448]\n"
        "stp q30, q31, [%2, #480]\n"
        : "=&r"(fpcr), "=&r"(fpsr) : "r"(exec_q) : "memory");
    check(fpcr == 0 && fpsr == 0);
    for (int i = 0; i < 512; i++) check(exec_q[i] == 0);
    return 0;
}

static __attribute__((noinline)) void load_vec31(u32 lo, u32 hi) {
    u32 buf[4] = {lo, lo, hi, hi};
    asm volatile("ldr q31, [%0]" : : "r"(buf) : "v31", "memory");
}

static __attribute__((noinline)) void store_vec31(u32 out[4]) {
    asm volatile("str q31, [%0]" : : "r"(out) : "memory");
}

static __attribute__((noinline)) void dirty_all_regs(void) {
    u32 pat[4] = {0x11223344u, 0x55667788u, 0xdeadbeefu, 0xcafebabeu};
    u64 ctl = 1u << 22; // RMode = +Inf
    asm volatile("msr fpcr, %0" : : "r"(ctl));
    asm volatile(
        "ldr q0,  [%0]\n" "ldr q1,  [%0]\n" "ldr q2,  [%0]\n" "ldr q3,  [%0]\n"
        "ldr q4,  [%0]\n" "ldr q5,  [%0]\n" "ldr q6,  [%0]\n" "ldr q7,  [%0]\n"
        "ldr q8,  [%0]\n" "ldr q9,  [%0]\n" "ldr q10, [%0]\n" "ldr q11, [%0]\n"
        "ldr q12, [%0]\n" "ldr q13, [%0]\n" "ldr q14, [%0]\n" "ldr q15, [%0]\n"
        "ldr q16, [%0]\n" "ldr q17, [%0]\n" "ldr q18, [%0]\n" "ldr q19, [%0]\n"
        "ldr q20, [%0]\n" "ldr q21, [%0]\n" "ldr q22, [%0]\n" "ldr q23, [%0]\n"
        "ldr q24, [%0]\n" "ldr q25, [%0]\n" "ldr q26, [%0]\n" "ldr q27, [%0]\n"
        "ldr q28, [%0]\n" "ldr q29, [%0]\n" "ldr q30, [%0]\n" "ldr q31, [%0]\n"
        : : "r"(pat) : "memory");
}

static int check_vec31(u32 lo, u32 hi) {
    u32 out[4] = {0};
    store_vec31(out);
    return out[0] == lo && out[1] == lo && out[2] == hi && out[3] == hi;
}

static __attribute__((aligned(16))) u8 arm_fp_buf[528];

static int check_ptrace_vec(void) {
    long child = four(220, 17, 0, 0, 0);
    check(child >= 0);
    if (child == 0) {
        if (four(117, 0, 0, 0, 0) != 0) call(94, 41, 0, 0);
        load_vec31(0x13579bdfu, 0x2468ace0u);
        long me = call(172, 0, 0, 0);
        call(129, me, 19, 0); // SIGSTOP
        int ok = check_vec31(0x13579bdfu, 0x778899aau);
        call(94, ok ? 0 : 42, 0, 0);
    }
    int status = 0;
    check(four(260, child, &status, 0, 0) == child);
    check((status & 0xff) == 0x7f && ((status >> 8) & 0xff) == 19);
    struct iovec iov = {arm_fp_buf, sizeof(arm_fp_buf)};
    check(four(117, 0x4204, child, 2u, &iov) == 0); // NT_PRFPREG
    check(iov.len == 528);
    u32 *q31 = (u32 *)(arm_fp_buf + 31 * 16);
    check(q31[0] == 0x13579bdfu && q31[1] == 0x13579bdfu &&
          q31[2] == 0x2468ace0u && q31[3] == 0x2468ace0u);
    q31[2] = 0x778899aau;
    q31[3] = 0x778899aau;
    check(four(117, 0x4205, child, 2u, &iov) == 0);
    check(four(117, 7, child, 0, 0) == 0);
    check(reap(child));
    return 0;
}
#endif

static char cpuinfo_buf[8192];

static int check_cpuinfo(int expect_avx) {
    long fd = four(56, (word)-100, "/proc/cpuinfo", 0, 0);
    check(fd >= 0);
    long total = 0;
    while (total < (long)sizeof(cpuinfo_buf)) {
        long n = call(63, fd, cpuinfo_buf + total, sizeof(cpuinfo_buf) - total);
        check(n >= 0);
        if (n == 0) break;
        total += n;
    }
    closefd(fd);
    check(total > 0);
#ifdef __x86_64__
    check(has_token(cpuinfo_buf, total, "sse2"));
    check(has_token(cpuinfo_buf, total, "avx") == expect_avx);
    if (expect_avx) check(has_token(cpuinfo_buf, total, "xsave"));
#else
    (void)expect_avx;
    check(has_token(cpuinfo_buf, total, "fp"));
    check(has_token(cpuinfo_buf, total, "asimd"));
#endif
    return 0;
}

int main(int argc, char **argv) {
    if (argc > 1 && argv[1][0] == 'e') {
        return check_exec_clean();
    }
#ifdef __x86_64__
    int avx = detect_avx();
#else
    int avx = 0;
#endif
    int rc = check_cpuinfo(avx);
    if (rc) return rc;

    // T2: page faults (demand anonymous RW, COW via fork, mprotect, file mmap)
    // and T7: fork inheritance & isolation while vector + FP control are live.
    long mem = six(222, 0, 4096, 3, 0x22, (word)-1, 0);
    check(mem > 0);
    volatile u32 *page = (volatile u32 *)mem;
    long mfd = call(279, "regfile", 0, 0); // memfd_create
    check(mfd >= 0);
    u32 seed = 0xabcdef01u;
    check(call(64, mfd, &seed, sizeof(seed)) == (long)sizeof(seed));
    long fmap = six(222, 0, 4096, 1, 2, mfd, 0); // PROT_READ | MAP_PRIVATE
    check(fmap > 0);

#ifdef __x86_64__
    set_mxcsr(0x3f80u);
    load_vec14(0x11112222u, 0x33334444u, avx);
    *page = 0x55aa55aau;
    check(*page == 0x55aa55aau);
    check(*(volatile u32 *)fmap == seed);
    check(call(226, mem, 4096, 1) == 0); // PROT_READ
    check(*page == 0x55aa55aau);
    check(call(226, mem, 4096, 3) == 0); // PROT_READ | PROT_WRITE
    *page = 0x66bb66bbu;
    check(get_mxcsr() == 0x3f80u);
    check(check_vec14(0x11112222u, 0x33334444u, avx));

    long child = four(220, 17, 0, 0, 0);
    check(child >= 0);
    if (child == 0) {
        // Trigger COW write fault while checking inherited FP/YMM.
        *page = 0x99887766u;
        int ok = (*page == 0x99887766u) &&
                 (get_mxcsr() == 0x3f80u) &&
                 check_vec14(0x11112222u, 0x33334444u, avx);
        set_mxcsr(0x1f80u);
        load_vec14(0xaaaa1111u, 0xbbbb2222u, avx);
        call(124, 0, 0, 0); // sched_yield
        ok &= (get_mxcsr() == 0x1f80u) && check_vec14(0xaaaa1111u, 0xbbbb2222u, avx);
        call(94, ok ? 0 : 43, 0, 0);
    }
    check(reap(child));
    check(*page == 0x66bb66bbu);
    check(get_mxcsr() == 0x3f80u);
    check(check_vec14(0x11112222u, 0x33334444u, avx));
    set_mxcsr(0x1f80u);

    rc = check_ptrace_vec(avx);
    if (rc) return rc;
#else
    load_vec31(0x11112222u, 0x33334444u);
    *page = 0x55aa55aau;
    check(*page == 0x55aa55aau);
    check(*(volatile u32 *)fmap == seed);
    check(call(226, mem, 4096, 1) == 0);
    check(*page == 0x55aa55aau);
    check(call(226, mem, 4096, 3) == 0);
    *page = 0x66bb66bbu;
    check(check_vec31(0x11112222u, 0x33334444u));

    long child = four(220, 17, 0, 0, 0);
    check(child >= 0);
    if (child == 0) {
        *page = 0x99887766u;
        int ok = (*page == 0x99887766u) && check_vec31(0x11112222u, 0x33334444u);
        load_vec31(0xaaaa1111u, 0xbbbb2222u);
        call(124, 0, 0, 0);
        ok &= check_vec31(0xaaaa1111u, 0xbbbb2222u);
        call(94, ok ? 0 : 43, 0, 0);
    }
    check(reap(child));
    check(*page == 0x66bb66bbu);
    check(check_vec31(0x11112222u, 0x33334444u));

    rc = check_ptrace_vec();
    if (rc) return rc;
#endif
    check(call(215, fmap, 4096, 0) == 0);
    closefd(mfd);
    check(call(215, mem, 4096, 0) == 0);

    // T7: execve must clear all FP/vector state and reset MXCSR/FPCR.
    long exec_child = four(220, 17, 0, 0, 0);
    check(exec_child >= 0);
    if (exec_child == 0) {
        char *args[3] = {argv[0], "exec", 0};
        char *envp[1] = {0};
#ifdef __x86_64__
        dirty_all_regs(avx);
#else
        dirty_all_regs();
#endif
        call(221, argv[0], args, envp);
        call(221, "/proc/self/exe", args, envp);
        call(94, 44, 0, 0);
    }
    check(reap(exec_child));
    return 0;
}
