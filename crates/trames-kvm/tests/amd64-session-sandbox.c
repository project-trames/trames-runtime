/* SPDX-License-Identifier: GPL-3.0-or-later */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <sched.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>
#define CHECK(x) do { if (!(x)) { dprintf(2, "sandbox line %d errno=%d\n", __LINE__, errno); _exit(1); } } while (0)
struct cap_header { uint32_t version; int32_t pid; };
struct cap_data { uint32_t effective, permitted, inheritable; };
int main(void) {
    struct cap_header header = {0, 0};
    CHECK(syscall(SYS_capget, &header, NULL) == 0 && header.version == 0x20080522);
    struct { uint32_t before; struct cap_data caps[2]; uint32_t after; } original;
    memset(&original, 0xa5, sizeof(original));
    CHECK(syscall(SYS_capget, &header, original.caps) == 0);
    CHECK(original.before == 0xa5a5a5a5 && original.after == original.before);
    CHECK(original.caps[0].effective & (1U << 21));
    void *bad = (void *)((uintptr_t)&header | UINT64_C(0xab00000000000000));
    CHECK(syscall(SYS_capget, bad, original.caps) == -1 && errno == EFAULT);
    CHECK(syscall(SYS_capset, bad, original.caps) == -1 && errno == EFAULT);
    CHECK(mkdir("sandbox-dir", 0700) == 0);
    int fd = open("sandbox-dir/base", O_CREAT | O_WRONLY, 0600);
    CHECK(fd >= 0 && close(fd) == 0);
    pid_t child = fork();
    CHECK(child >= 0);
    if (child == 0) {
        /* Native comparison MUST isolate before changing any mount; the PVE
           host and its running services keep their original mount namespace. */
        CHECK(unshare(CLONE_NEWNS) == 0);
        CHECK(mount(NULL, "/", NULL, MS_SLAVE | MS_REC, NULL) == 0);
        CHECK(mount("tmpfs", "sandbox-dir", "tmpfs", MS_NOSUID | MS_NODEV, "size=1048576,mode=700") == 0);
        CHECK(access("sandbox-dir/base", F_OK) == -1 && errno == ENOENT);
        fd = open("sandbox-dir/private", O_CREAT | O_WRONLY, 0600);
        CHECK(fd >= 0 && close(fd) == 0);
        CHECK(syscall(SYS_mount, NULL, bad, NULL, MS_PRIVATE, NULL) == -1 && errno == EFAULT);
        struct cap_data dropped[2];
        memcpy(dropped, original.caps, sizeof(dropped));
        dropped[0].effective &= ~(1U << 21);
        CHECK(syscall(SYS_capset, &header, dropped) == 0);
        struct cap_data observed[2];
        CHECK(syscall(SYS_capget, &header, observed) == 0 && memcmp(dropped, observed, sizeof(dropped)) == 0);
        CHECK(mount(NULL, "sandbox-dir", NULL, MS_PRIVATE, NULL) == -1 && errno == EPERM);
        CHECK(umount2("sandbox-dir", MNT_DETACH) == -1 && errno == EPERM);
        CHECK(syscall(SYS_capset, &header, original.caps) == 0);
        CHECK(syscall(SYS_umount2, "sandbox-dir", UINT64_C(0x100000000) | MNT_DETACH) == 0);
        CHECK(access("sandbox-dir/base", F_OK) == 0);
        _exit(0);
    }
    int status;
    CHECK(waitpid(child, &status, 0) == child && WIFEXITED(status) && WEXITSTATUS(status) == 0);
    struct cap_data after[2];
    CHECK(syscall(SYS_capget, &header, after) == 0 && memcmp(original.caps, after, sizeof(after)) == 0);
    CHECK(access("sandbox-dir/private", F_OK) == -1 && errno == ENOENT);
    CHECK(unlink("sandbox-dir/base") == 0 && rmdir("sandbox-dir") == 0);
    CHECK(write(1, "sandbox-amd64 ok\n", 17) == 17);
    return 0;
}
