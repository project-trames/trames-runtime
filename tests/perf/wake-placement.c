// SPDX-License-Identifier: GPL-3.0-or-later
// cc -O2 -Wall -Wextra -Werror -pthread wake-placement.c -o wake-placement
// ./wake-placement 12 [pin]   (pin assumes contiguous CPUs starting at 0)
// Alternate fixed work and a shared pool. Report logical CPU samples, not
// physical core identities. Avoid locks and output inside the measured loop.
#define _GNU_SOURCE
#include <limits.h>
#include <pthread.h>
#include <sched.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

struct sample {
    _Alignas(128) unsigned long start;
    unsigned long end, result, done;
    int cpu[11];
};
static struct sample *samples;
static pthread_barrier_t gate;
static atomic_ulong next;
static unsigned count;
static int pin;

static unsigned long now(void) {
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts)) abort();
    return ts.tv_sec * 1000000000UL + ts.tv_nsec;
}

static void sync_workers(void) {
    int rc = pthread_barrier_wait(&gate);
    if (rc && rc != PTHREAD_BARRIER_SERIAL_THREAD) abort();
}

static void *worker(void *arg) {
    struct sample *s = arg;
    unsigned long id = s - samples;
    if (pin) {
        size_t size = CPU_ALLOC_SIZE(count);
        cpu_set_t *mask = CPU_ALLOC(count);
        if (!mask) abort();
        CPU_ZERO_S(size, mask);
        CPU_SET_S(id, size, mask);
        if (sched_setaffinity(0, size, mask)) { perror("affinity"); exit(1); }
        CPU_FREE(mask);
    }
    for (int trial = 0; trial < 8; ++trial) {
        if (!id) atomic_store(&next, 0);
        sync_workers();
        unsigned long x = id + 21, done = 0;
        int q = 0;
        s->cpu[q++] = sched_getcpu();
        s->start = now();
        while (trial & 1 ? atomic_fetch_add_explicit(&next, 1, memory_order_relaxed) < count * 40UL
                         : done < 40) {
            unsigned long loops = 62500;
#if defined(__aarch64__)
            asm volatile("1:\n.rept 16\nmadd %0,%0,%0,%0\n.endr\nsubs %1,%1,#1\nb.ne 1b"
                         : "+&r"(x), "+r"(loops) :: "cc");
#elif defined(__x86_64__)
            asm volatile("1:\n.rept 16\nimul %0,%0\nadd $1,%0\n.endr\ndec %1\njnz 1b"
                         : "+&r"(x), "+r"(loops) :: "cc");
#else
            for (; loops; --loops)
                for (int i = 0; i < 16; ++i) x = x * x + 1;
#endif
            if (++done % 4 == 0 && q < 11) s->cpu[q++] = sched_getcpu();
        }
        s->end = now();
        s->result = x;
        s->done = done;
        sync_workers();
        if (id) continue;
        unsigned long first = ULONG_MAX, last = 0, total = 0;
        for (unsigned i = 0; i < count; ++i) {
            if (samples[i].start < first) first = samples[i].start;
            if (samples[i].end > last) last = samples[i].end;
            total += samples[i].done;
        }
        if (total != count * 40UL) abort();
        printf("%s %d %lu", trial & 1 ? "pool" : "fixed", trial, last - first);
        for (unsigned i = 0; i < count; ++i) {
            printf(" %lu:", samples[i].done);
            for (unsigned j = 0; j <= samples[i].done / 4 && j < 11; ++j) {
                if (samples[i].cpu[j] < 0) abort();
                printf("%s%d", j ? "," : "", samples[i].cpu[j]);
            }
        }
        putchar('\n');
    }
    return NULL;
}

int main(int argc, char **argv) {
    if (argc < 2 || argc > 3 || (argc == 3 && strcmp(argv[2], "pin"))) return 2;
    char *end;
    unsigned long n = strtoul(argv[1], &end, 10);
    if (!n || *end || n > UINT_MAX || n > SIZE_MAX / sizeof(*samples)) return 2;
    count = n;
    pin = argc == 3;
    samples = aligned_alloc(_Alignof(struct sample), n * sizeof(*samples));
    pthread_t *ids = calloc(n, sizeof(*ids));
    if (!samples || !ids || pthread_barrier_init(&gate, NULL, count)) return 1;
    for (unsigned i = 1; i < count; ++i)
        if (pthread_create(&ids[i], NULL, worker, samples + i)) return 1;
    worker(samples);
    for (unsigned i = 1; i < count; ++i)
        if (pthread_join(ids[i], NULL)) return 1;
    free(ids);
    free(samples);
    return pthread_barrier_destroy(&gate) != 0;
}
