// SPDX-License-Identifier: GPL-3.0-or-later
// Identical static Linux timer wrapper for direct and Trames execution.
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>
static uint64_t now(void) {
    struct timespec t;
    if (clock_gettime(CLOCK_MONOTONIC, &t))
        abort();
    return (uint64_t)t.tv_sec * 1000000000 + t.tv_nsec;
}
int main(int argc, char **argv) {
    if (argc < 3)
        return 2;
    uint64_t start = now();
    pid_t pid = fork();
    if (pid < 0)
        return 3;
    if (!pid) {
        int fd = open(argv[1], O_WRONLY | O_CREAT | O_TRUNC, 0600);
        if (fd < 0 || dup2(fd, 1) < 0)
            _exit(4);
        close(fd);
        execv(argv[2], argv + 2);
        _exit(5);
    }
    int status;
    if (waitpid(pid, &status, 0) != pid)
        return 6;
    uint64_t elapsed = now() - start;
    printf("{\"elapsed_ns\":%llu,\"wait_status\":%d}\n", (unsigned long long)elapsed, status);
    return status ? 7 : 0;
}
