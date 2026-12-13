// SPDX-License-Identifier: GPL-3.0-or-later
// Run as an ordinary user in a Linux VM. Only child processes are created.
#define _GNU_SOURCE
#include <errno.h>
#include <linux/sched.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

struct test {
    const char *name;
    size_t size;
    uint64_t flags;
    unsigned int signal;
};

int main(void) {
    static const struct test cases[] = {
        {"short", 63, 0, SIGCHLD},
        {"v0", 64, 0, SIGCHLD},
        {"partial", 65, 0, SIGCHLD},
        {"v1", 80, 0, SIGCHLD},
        {"v2", 88, 0, SIGCHLD},
        {"zero-tail", 96, 0, SIGCHLD},
        {"nonzero-tail", 96, 0, SIGCHLD},
        {"large", 4097, 0, SIGCHLD},
        {"signal-in-flags", 88, SIGCHLD, 0},
        {"invalid-signal", 88, 0, 65},
        {"detached", 88, CLONE_DETACHED, SIGCHLD},
        {"sighand", 88, CLONE_SIGHAND, SIGCHLD},
        {"clear-sighand", 88, CLONE_CLEAR_SIGHAND, SIGCHLD},
        {"conflicting-sighand", 88, CLONE_CLEAR_SIGHAND | CLONE_SIGHAND, SIGCHLD},
        {"thread-signal", 88, CLONE_THREAD, SIGCHLD},
        {"thread", 88, CLONE_THREAD, 0},
        {"mount-fs", 88, CLONE_NEWNS | CLONE_FS, SIGCHLD},
        {"ipc-sem", 88, CLONE_NEWIPC | CLONE_SYSVSEM, SIGCHLD},
        {"user-fs", 88, CLONE_NEWUSER | CLONE_FS, SIGCHLD},
        {"short-cgroup", 80, CLONE_INTO_CGROUP, SIGCHLD},
        {"invalid-cgroup", 88, CLONE_INTO_CGROUP, SIGCHLD},
        {"pidfd", 88, CLONE_PIDFD, SIGCHLD},
        {"pidfd-parent", 88, CLONE_PIDFD | CLONE_PARENT_SETTID, SIGCHLD},
        {"pidfd-alias", 88, CLONE_PIDFD | CLONE_PARENT_SETTID, SIGCHLD},
        {"stack-only", 88, 0, SIGCHLD},
        {"size-only", 88, 0, SIGCHLD},
        {"set-tid-only", 88, 0, SIGCHLD},
    };
    for (size_t i = 0; i < sizeof(cases)/sizeof(*cases); i++) {
        const struct test *t = &cases[i];
        struct { struct clone_args a; uint64_t tail; } input = {0};
        int pidfd = -1, tid = -1;
        input.a.flags = t->flags;
        input.a.exit_signal = t->signal;
        input.a.pidfd = (uintptr_t)&pidfd;
        input.a.parent_tid = (uintptr_t)&tid;
        if (!strcmp(t->name, "nonzero-tail")) input.tail = 1;
        if (!strcmp(t->name, "invalid-cgroup")) input.a.cgroup = UINT64_MAX;
        if (!strcmp(t->name, "pidfd-alias")) input.a.parent_tid = input.a.pidfd;
        if (!strcmp(t->name, "stack-only")) input.a.stack = (uintptr_t)&input;
        if (!strcmp(t->name, "size-only")) input.a.stack_size = 4096;
        if (!strcmp(t->name, "set-tid-only")) input.a.set_tid = (uintptr_t)&tid;
        long child = syscall(SYS_clone3, &input, t->size);
        if (!child) _exit(0);
        int error = child < 0 ? errno : 0;
        if (child > 0) {
            int status;
            if (waitpid(child, &status, __WALL) != child || status) return 1;
            if ((t->flags & CLONE_PIDFD) && pidfd < 0) return 1;
            if ((t->flags & CLONE_PARENT_SETTID) && tid != child) return 1;
        }
        if (pidfd >= 0) close(pidfd);
        printf("%s %d\n", t->name, error);
    }
    return 0;
}
