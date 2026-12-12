// SPDX-License-Identifier: GPL-3.0-or-later
// Run the same Linux ELF before and after changing the kernel placement.
// cc -O2 -Wall -Wextra -Werror -pthread kernel-entry.c -o kernel-entry
#define _GNU_SOURCE
#include <errno.h>
#include <inttypes.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static inline long raw_tid(void) {
#if defined(__x86_64__)
    long id;
    __asm__ volatile("syscall" : "=a"(id) : "a"(SYS_gettid) : "rcx","r11","memory","cc");
    return id;
#elif defined(__aarch64__)
    register long id __asm__("x0");
    register long nr __asm__("x8") = SYS_gettid;
    __asm__ volatile("svc #0" : "=r"(id) : "r"(nr) : "memory","cc");
    return id;
#else
#error unsupported guest ABI
#endif
}

static uint64_t now(void) {
    struct timespec t;
    if (clock_gettime(CLOCK_MONOTONIC, &t)) abort();
    return (uint64_t)t.tv_sec * 1000000000 + t.tv_nsec;
}

// Keep the marker live across the actual syscall. Check the upper bank too
// when building with -mavx for a guest that advertises AVX.
static int vector_check(void) {
    unsigned char src[32], dst[32];
    for (unsigned i = 0; i < sizeof(src); i++) src[i] = (unsigned char)(raw_tid() + i);
    long expected = raw_tid();
#if defined(__x86_64__)
    long tid;
#ifdef __AVX__
#define LOAD "vmovdqu (%2), %%ymm15\n"
#define STORE "vmovdqu %%ymm15, (%3)\n"
#else
#define LOAD "movdqu (%2), %%xmm15\nmovdqu 16(%2), %%xmm14\n"
#define STORE "movdqu %%xmm15, (%3)\nmovdqu %%xmm14, 16(%3)\n"
#endif
    __asm__ volatile(LOAD "syscall\n" STORE : "=&a"(tid)
                     : "0"(SYS_gettid), "r"(src), "r"(dst)
                     : "rcx","r11","xmm14","xmm15","memory","cc");
#elif defined(__aarch64__)
    register long tid __asm__("x0");
    register long nr __asm__("x8") = SYS_gettid;
    __asm__ volatile("ldp q30,q31,[%2]\nsvc #0\nstp q30,q31,[%3]"
                     : "=&r"(tid) : "r"(nr), "r"(src), "r"(dst)
                     : "v30","v31","memory","cc");
#endif
    return tid == expected && !memcmp(src, dst, sizeof(src));
}

static void *thread_exec(void *arg) {
    long tid = raw_tid();
    if (tid <= 0 || tid == getpid() || !vector_check()) _exit(21);
    char leader[32];
    snprintf(leader, sizeof(leader), "%ld", (long)getpid());
    execl((const char *)arg, (const char *)arg, leader, (char *)NULL);
    _exit(22);
}

int main(int argc, char **argv) {
    long tid = raw_tid();
    if (tid <= 0 || tid != getpid() || !vector_check()) return 10;
    if (argc == 2) return tid == strtol(argv[1], NULL, 10) ? 0 : 11;
    if (argc != 1) return 12;
    pid_t child = fork();
    if (child < 0) return 13;
    if (!child) {
        pthread_t peer;
        if (raw_tid() == tid || raw_tid() != getpid()) _exit(14);
        if (pthread_create(&peer, NULL, thread_exec, argv[0])) _exit(15);
        pthread_join(peer, NULL);
        _exit(16);
    }
    int status;
    if (waitpid(child, &status, 0) != child || !WIFEXITED(status) || WEXITSTATUS(status)) {
        fprintf(stderr, "fork/thread/exec identity check failed\n");
        return 17;
    }
    enum { count = 2048 };
    for (int trial = -1; trial < 9; trial++) {
        uint64_t begin = now();
        for (int i = 0; i < count; i++) __asm__ volatile("" ::: "memory");
        uint64_t middle = now();
        for (int i = 0; i < count; i++) if (raw_tid() != tid) return 18;
        uint64_t end = now();
        if (middle < begin || end <= middle) return 19;
        if (trial >= 0)
            printf("{\"trial\":%d,\"calls\":%d,\"loop_ns\":%" PRIu64
                   ",\"gettid_ns\":%" PRIu64 "}\n", trial, count, middle-begin, end-middle);
    }
    return 0;
}
