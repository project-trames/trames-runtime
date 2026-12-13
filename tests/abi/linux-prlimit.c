// SPDX-License-Identifier: GPL-3.0-or-later
// Only the short-lived probe's own soft file descriptor limit is changed.
#define _GNU_SOURCE
#include <errno.h>
#include <stdint.h>
#include <stdio.h>
#include <sys/resource.h>
#include <sys/syscall.h>
#include <unistd.h>

static int exchange(const char *name, int pid, unsigned resource,
                    const void *next, void *old, int expected) {
    int err = syscall(SYS_prlimit64, pid, resource, next, old) ? errno : 0;
    printf("%s %d\n", name, err);
    return err != expected;
}

int main(void) {
    struct rlimit64 before, after;
    if (exchange("read", 0, RLIMIT_NOFILE, NULL, &before, 0)) return 1;
    if (before.rlim_cur < 8) return 2;
    struct rlimit64 change = {before.rlim_cur - 1, before.rlim_max};
    struct rlimit64 invalid = {2, 1};
    void *bad = (void *)(uintptr_t)1;
    int failed = exchange("input-first", -1, ~0U, bad, NULL, EFAULT);
    failed |= exchange("lookup-first", -1, ~0U, &invalid, NULL, ESRCH);
    failed |= exchange("bad-resource", 0, ~0U, NULL, NULL, EINVAL);
    failed |= exchange("bad-pair", 0, RLIMIT_NOFILE, &invalid, NULL, EINVAL);
    failed |= exchange("output-fault", 0, RLIMIT_NOFILE, &change, bad, EFAULT);
    if (exchange("committed", 0, RLIMIT_NOFILE, NULL, &after, 0)) return 3;
    if (after.rlim_cur != change.rlim_cur || after.rlim_max != change.rlim_max) return 4;
    failed |= exchange("alias", 0, RLIMIT_NOFILE, &before, &before, 0);
    if (before.rlim_cur != after.rlim_cur || before.rlim_max != after.rlim_max) return 5;
    return failed;
}
