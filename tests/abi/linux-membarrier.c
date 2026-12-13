// SPDX-License-Identifier: GPL-3.0-or-later
#define _GNU_SOURCE
#include <errno.h>
#include <stdio.h>
#include <unistd.h>
#include <sys/syscall.h>
#include <sys/wait.h>

static long call(const char *name, unsigned command, unsigned flags) {
    long result = syscall(SYS_membarrier, command, flags, 0);
    result = result < 0 ? -errno : result;
    printf("%s %ld\n", name, result);
    return result;
}

int main(int argc, char **argv) {
    setbuf(stdout, NULL);
    if (argc > 1) return call("exec", 512, 0) != 0;
    long supported = call("query", 0, 0);
    if (supported < 0 || (supported & 543) != 543) return 1;
    if (call("bad-flags", 0, 1) != -EINVAL) return 1;
    if (call("unknown", 1U << 31, 0) != -EINVAL) return 1;
    if (call("initial", 512, 0) != 0) return 1;
    if (call("unregistered-private", 8, 0) != -EPERM) return 1;
    if (call("global-expedited", 2, 0) != 0) return 1;
    if (call("register-global", 4, 0) != 0) return 1;
    if (call("register-private", 16, 0) != 0) return 1;
    if (call("again", 16, 0) != 0) return 1;
    if (call("registered-private", 8, 0) != 0) return 1;
    if (call("registered", 512, 0) != 20) return 1;
    pid_t child = fork();
    if (child < 0) return 2;
    if (!child) {
        if (call("fork", 512, 0) != 20) return 1;
        execl("/proc/self/exe", argv[0], "exec", NULL);
        _exit(3);
    }
    int status;
    if (waitpid(child, &status, 0) != child || status) return 4;
    if (call("parent", 512, 0) != 20) return 1;
    return 0;
}
