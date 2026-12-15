// SPDX-License-Identifier: GPL-3.0-or-later
// Static probe for the normal session defaults. Only changes its own soft limit.
#define _GNU_SOURCE
#include <errno.h>
#include <stdio.h>
#include <sys/mman.h>
#include <sys/resource.h>
#include <unistd.h>

#define ANON (MAP_PRIVATE | MAP_ANONYMOUS)

static int reservations(size_t p) {
    const size_t count = 65537;
    const size_t length = (count + 2) * 4 * p;
    char *base = mmap(NULL, length, PROT_NONE, ANON, -1, 0);
    if (base == MAP_FAILED || munmap(base, length)) return 1;
    for (size_t i = 0; i < count; i++) {
        char *at = base + i * 4 * p;
        if (mmap(at, 3 * p, PROT_NONE, ANON | MAP_FIXED_NOREPLACE, -1, 0) != at) {
            printf("reserve %zu errno %d\n", i, errno);
            return 1;
        }
    }
    char *target = base + count * 4 * p;
    if (mprotect(base + p, p, PROT_READ | PROT_WRITE)) return 1;
    base[p] = 42;
    if (munmap(base + 5 * p, p)) return 1;
    if (mremap(base + 8 * p, 3 * p, 4 * p, MREMAP_MAYMOVE | MREMAP_FIXED, target) != target) return 1;
    if (mprotect(target, 4 * p, PROT_READ | PROT_WRITE)) return 1;
    target[3 * p] = 17;
    if (base[p] != 42 || target[3 * p] != 17 || munmap(base, length)) return 1;
    puts("reserve split move release ok");
    return 0;
}

static int address_limit(size_t p) {
    struct rlimit before;
    if (getrlimit(RLIMIT_AS, &before)) return 1;
    struct rlimit low = {p, before.rlim_max};
    char *a = mmap(NULL, 4 * p, PROT_READ | PROT_WRITE, ANON, -1, 0);
    char *b = mmap(NULL, p, PROT_READ, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    if (a == MAP_FAILED || b == MAP_FAILED || munmap(a + 2 * p, 2 * p)) return 1;
    a[0] = 23;
    if (setrlimit(RLIMIT_AS, &low)) return 1;
    int growth = mremap(a, 2 * p, 3 * p, 0) == MAP_FAILED ? errno : 0;
    int duplicate = mremap(b, 0, p, MREMAP_MAYMOVE) == MAP_FAILED ? errno : 0;
    int invalid = mremap(a, 0, p, MREMAP_MAYMOVE) == MAP_FAILED ? errno : 0;
    int shrink = mremap(a, 2 * p, p, 0) == MAP_FAILED ? errno : 0;
    if (setrlimit(RLIMIT_AS, &before)) return 1;
    printf("growth %d duplicate %d private %d shrink %d retained %d\n",
           growth, duplicate, invalid, shrink, a[0]);
    return growth != ENOMEM || duplicate != ENOMEM || invalid != EINVAL || shrink || a[0] != 23;
}

int main(void) {
    size_t page = sysconf(_SC_PAGESIZE);
    int failed = address_limit(page);
    return reservations(page) | failed;
}
