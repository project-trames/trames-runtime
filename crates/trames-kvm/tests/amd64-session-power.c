/* SPDX-License-Identifier: GPL-3.0-or-later */
/* GUEST ONLY: the runner never invokes this ELF natively. */
#define _GNU_SOURCE
#include <errno.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>
#define CHECK(x) do { if (!(x)) { dprintf(2, "power line %d errno=%d\n", __LINE__, errno); _exit(1); } } while (0)
int main(int argc, char **argv) {
    /* Fail before any power call if invoked accidentally from a host shell. */
    CHECK(getpid() == 1 && argc == 1);
    int halt = strcmp(argv[0], "/halt-test") == 0;
    CHECK(halt || strcmp(argv[0], "/poweroff-test") == 0);
    uint32_t command = halt ? 0xcdef0123 : 0x4321fedc;
    pid_t child = fork();
    CHECK(child >= 0);
    if (child == 0) {
        struct { uint32_t version; int32_t pid; } header = {0x20080522, 0};
        struct { uint32_t effective, permitted, inheritable; } caps[2];
        CHECK(syscall(SYS_capget, &header, caps) == 0);
        caps[0].effective &= ~(1U << 22); /* CAP_SYS_BOOT */
        CHECK(syscall(SYS_capset, &header, caps) == 0);
        CHECK(syscall(SYS_reboot, 0xfee1dead, 0x28121969, command, 0) == -1 && errno == EPERM);
        _exit(0);
    }
    int status;
    CHECK(waitpid(child, &status, 0) == child && WIFEXITED(status) && WEXITSTATUS(status) == 0);
    CHECK(syscall(SYS_reboot, 0, 0x28121969, command, 0) == -1 && errno == EINVAL);
    CHECK(syscall(SYS_reboot, 0xfee1dead, 0x28121969, 123, 0) == -1 && errno == EINVAL);
    CHECK(syscall(SYS_reboot, 0xfee1dead, 0x28121969, 0x01234567, 0) == -1 && errno == EOPNOTSUPP);
    int ready[2], blocked[2];
    CHECK(pipe(ready) == 0 && pipe(blocked) == 0);
    child = fork();
    CHECK(child >= 0);
    if (child == 0) {
        CHECK(write(ready[1], "R", 1) == 1);
        char byte;
        CHECK(read(blocked[0], &byte, 1) == 1);
        _exit(99); /* The guest shutdown must retire this blocked child. */
    }
    char byte;
    CHECK(read(ready[0], &byte, 1) == 1 && byte == 'R');
    const char *marker = halt ? "halt-amd64 ok\n" : "poweroff-amd64 ok\n";
    CHECK(write(1, marker, strlen(marker)) == (ssize_t)strlen(marker));
    syscall(SYS_reboot, UINT64_C(0xaaaa0000fee1dead), UINT64_C(0xbbbb000028121969),
            UINT64_C(0xcccc000000000000) | command, UINT64_MAX);
    CHECK(0); /* Successful guest power control never returns. */
}
