/* SPDX-License-Identifier: GPL-3.0-or-later */
#define _GNU_SOURCE
#include <errno.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/prctl.h>
#include <sys/syscall.h>
#include <sys/utsname.h>
#include <sys/wait.h>
#include <unistd.h>
#define CHECK(x) do { if (!(x)) { dprintf(2, "personality line %d errno=%d\n", __LINE__, errno); _exit(1); } } while (0)
static long personality(uint64_t value) { return syscall(SYS_personality, value); }
int main(void) {
    CHECK(personality(UINT32_MAX) == 0);
    struct utsname before, changed, restored;
    CHECK(uname(&before) == 0);
    pid_t child = fork();
    CHECK(child >= 0);
    if (child == 0) {
        CHECK(personality(UINT64_C(0x100000000) | 0x20000) == 0);
        CHECK(personality(UINT64_MAX) == 0x20000);
        CHECK(uname(&changed) == 0 && strncmp(changed.release, "2.6.", 4) == 0);
        CHECK(personality(0) == 0x20000);
        CHECK(uname(&restored) == 0 && strcmp(before.release, restored.release) == 0);
        struct instruction { unsigned short code; unsigned char yes, no; unsigned value; };
        struct instruction code[] = {
            {0x20, 0, 0, 4}, {0x15, 1, 0, 0xc000003e}, {0x06, 0, 0, 0x80000000},
            {0x20, 0, 0, 0}, {0x15, 0, 5, SYS_personality},
            {0x20, 0, 0, 20}, {0x15, 0, 2, 0},
            {0x20, 0, 0, 16}, {0x15, 1, 0, 0},
            {0x06, 0, 0, 0x00050000 | EPERM}, {0x06, 0, 0, 0x7fff0000},
        };
        struct { unsigned short count; struct instruction *code; } program = {11, code};
        CHECK(prctl(PR_SET_NO_NEW_PRIVS, 1UL, 0UL, 0UL, 0UL) == 0);
        CHECK(syscall(SYS_seccomp, 1, 0, &program) == 0);
        CHECK(personality(0) == 0);
        CHECK(personality(0x20000) == -1 && errno == EPERM);
        CHECK(personality(UINT32_MAX) == -1 && errno == EPERM);
        CHECK(personality(UINT64_C(0x100000000)) == -1 && errno == EPERM);
        _exit(0);
    }
    int status;
    CHECK(waitpid(child, &status, 0) == child && WIFEXITED(status) && WEXITSTATUS(status) == 0);
    CHECK(personality(UINT32_MAX) == 0);
    CHECK(uname(&restored) == 0 && strcmp(before.release, restored.release) == 0);
    CHECK(write(1, "personality-amd64 ok\n", 21) == 21);
    return 0;
}
