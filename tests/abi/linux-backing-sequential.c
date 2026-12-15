// SPDX-License-Identifier: GPL-3.0-or-later
// Time the complete process. Two writers fault disjoint 4 MiB halves.
#define _GNU_SOURCE
#include <pthread.h>
#include <stdio.h>
#include <sys/mman.h>

static void *touch(void *ptr) {
    volatile char *p = ptr;
    for (long i = 0; i < 1024; i++)
        p[i * 4096] = 42;
    return NULL;
}

// An argument selects a large, sparsely reached object for the RSS comparison.
int main(int argc, char **argv) {
    (void)argv;
    if (argc > 1) {
        const size_t size = 256UL << 20;
        volatile char *q = mmap(NULL, size, PROT_READ | PROT_WRITE,
                                MAP_ANONYMOUS | MAP_SHARED, -1, 0);
        if (q == MAP_FAILED)
            return 5;
        q[0] = 19;
        q[size - 1] = 23;
        if (q[0] + q[size - 1] != 42 || munmap((void *)q, size))
            return 6;
        puts("ok");
        return 0;
    }
    char *p = mmap(NULL, 8 << 20, PROT_READ | PROT_WRITE,
                   MAP_ANONYMOUS | MAP_SHARED, -1, 0);
    if (p == MAP_FAILED)
        return 1;
    pthread_t thread;
    if (pthread_create(&thread, NULL, touch, p + (4 << 20)))
        return 2;
    touch(p);
    if (pthread_join(thread, NULL))
        return 3;
    for (long i = 0; i < 2048; i++)
        if (p[i * 4096] != 42)
            return 4;
    puts("ok");
    return 0;
}
