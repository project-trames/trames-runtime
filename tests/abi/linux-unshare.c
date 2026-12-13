// SPDX-License-Identifier: GPL-3.0-or-later
// Separate thread groups sharing a VM, with and without shared dispositions.
#define _GNU_SOURCE
#include <errno.h>
#include <sched.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/wait.h>
#include <unistd.h>

static int hold(void *pipe_read) {
    char c;
    return read(*(int *)pipe_read, &c, 1) != 1;
}

int main(void) {
    int flags[] = {CLONE_THREAD, CLONE_SIGHAND, CLONE_VM, CLONE_VM | CLONE_SIGHAND};
    for (int shared = 0; shared < 2; ++shared) {
        int gate[2];
        char *stack = malloc(65536);
        if (!stack || pipe(gate)) return 1;
        int pid = clone(hold, stack + 65536, SIGCHLD | CLONE_VM |
                        (shared ? CLONE_SIGHAND : 0), &gate[0]);
        if (pid < 0) return 1;
        for (int stage = 0; stage < 2; ++stage) {
            if (stage) {
                int status;
                if (write(gate[1], "x", 1) != 1 ||
                    waitpid(pid, &status, 0) != pid || status) return 1;
            }
            for (size_t i = 0; i < sizeof(flags) / sizeof(*flags); ++i) {
                int error = unshare(flags[i]) ? errno : 0;
                printf("%d %d %#x %d\n", shared, stage, flags[i], error);
            }
        }
        close(gate[0]);
        close(gate[1]);
        free(stack);
    }
    return 0;
}
