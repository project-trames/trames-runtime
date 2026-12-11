/* SPDX-License-Identifier: GPL-3.0-or-later */
#define _GNU_SOURCE
#include <errno.h>
#include <sched.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/syscall.h>
#include <sys/utsname.h>
#include <sys/wait.h>
#include <unistd.h>
#define CHECK(x) do { if (!(x)) { dprintf(2, "system-info line %d errno=%d\n", __LINE__, errno); _exit(1); } } while (0)
static uint64_t field(const unsigned char *bytes, unsigned offset) {
    uint64_t value;
    memcpy(&value, bytes + offset, sizeof(value));
    return value;
}
int main(void) {
    struct { uint64_t before; unsigned char wire[112]; uint64_t after; } info;
    memset(&info, 0xa5, sizeof(info));
    CHECK(syscall(SYS_sysinfo, info.wire) == 0);
    CHECK(info.before == UINT64_C(0xa5a5a5a5a5a5a5a5) && info.after == info.before);
    uint32_t unit;
    memcpy(&unit, info.wire + 104, sizeof(unit));
    CHECK(unit > 0 && field(info.wire, 32) > 0);
    CHECK(field(info.wire, 40) <= field(info.wire, 32));
    CHECK(sysconf(_SC_PHYS_PAGES) > 0 && sysconf(_SC_AVPHYS_PAGES) > 0);
    void *bad = (void *)((uintptr_t)info.wire | UINT64_C(0xab00000000000000));
    CHECK(syscall(SYS_sysinfo, bad) == -1 && errno == EFAULT);
    struct utsname original;
    CHECK(uname(&original) == 0);
    pid_t child = fork();
    CHECK(child >= 0);
    if (child == 0) {
        /* Native comparison must never alter the PVE host's UTS identity. */
        CHECK(unshare(CLONE_NEWUTS) == 0);
        const char name[] = "trames-amd64-uts";
        CHECK(syscall(SYS_sethostname, name, UINT64_C(0x100000000) | (sizeof(name) - 1)) == 0);
        CHECK(syscall(SYS_setdomainname, name, sizeof(name) - 1) == 0);
        struct utsname uts;
        CHECK(uname(&uts) == 0);
        CHECK(strcmp(uts.nodename, name) == 0 && strcmp(uts.domainname, name) == 0);
        CHECK(syscall(SYS_sethostname, bad, sizeof(name) - 1) == -1 && errno == EFAULT);
        CHECK(syscall(SYS_setdomainname, name, 65) == -1 && errno == EINVAL);
        CHECK(uname(&uts) == 0 && strcmp(uts.nodename, name) == 0 && strcmp(uts.domainname, name) == 0);
        _exit(0);
    }
    int status;
    CHECK(waitpid(child, &status, 0) == child && WIFEXITED(status) && WEXITSTATUS(status) == 0);
    struct utsname after;
    CHECK(uname(&after) == 0);
    CHECK(strcmp(original.nodename, after.nodename) == 0 && strcmp(original.domainname, after.domainname) == 0);
    CHECK(write(1, "system-info-amd64 ok\n", 21) == 21);
    return 0;
}
