// SPDX-License-Identifier: GPL-3.0-or-later
// Check the 64-bit ABI and the order of observation and user stores.
#define _GNU_SOURCE
#include <errno.h>
#include <linux/futex.h>
#include <stdint.h>
#include <stdio.h>
#include <sys/resource.h>
#include <sys/syscall.h>
#include <sys/times.h>
#include <unistd.h>

_Static_assert(sizeof(struct rusage) == 144, "64-bit rusage");
_Static_assert(sizeof(struct tms) == 32, "64-bit tms");
_Static_assert(sizeof(struct robust_list_head) == 24, "64-bit robust list");

int main(void) {
    struct rusage usage;
    void *bad = (void *)(uintptr_t)1;
    for (int who = -1; who <= 1; ++who) {
        if (syscall(SYS_getrusage, who, &usage)) return 1;
        if (usage.ru_utime.tv_usec < 0 || usage.ru_utime.tv_usec >= 1000000) return 2;
    }
    if (syscall(SYS_getrusage, 3, bad) != -1 || errno != EINVAL) return 3;
    if (syscall(SYS_getrusage, 0, bad) != -1 || errno != EFAULT) return 4;
    puts("rusage scopes and errors ok");

    struct tms ticks;
    if (sysconf(_SC_CLK_TCK) != 100) return 5;
    long start = syscall(SYS_times, NULL);
    if (start == -1 || syscall(SYS_times, &ticks) < start) return 6;
    puts("times null and non-null ok");

    uintptr_t head = 0, length = 0;
    if (syscall(SYS_get_robust_list, 0, &head, &length) || length != 24) return 7;
    uintptr_t value = 99;
    if (syscall(SYS_get_robust_list, 0, &value, bad) != -1 || errno != EFAULT || value != 99) return 8;
    if (syscall(SYS_get_robust_list, 0, bad, &value) != -1 || errno != EFAULT || value != 24) return 9;
    if (syscall(SYS_get_robust_list, 0, &value, &value) || value != head) return 10;
    puts("robust length, fault prefixes and alias ok");
    return 0;
}
