/* SPDX-License-Identifier: GPL-3.0-or-later */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/statfs.h>
#include <sys/statvfs.h>
#include <sys/syscall.h>
#include <unistd.h>

_Static_assert(sizeof(struct statfs) == 120, "LP64 statfs");
_Static_assert(offsetof(struct statfs, f_fsid) == 56, "fsid offset");
_Static_assert(offsetof(struct statfs, f_namelen) == 64, "name limit offset");
_Static_assert(offsetof(struct statfs, f_frsize) == 72, "fragment size offset");
_Static_assert(offsetof(struct statfs, f_flags) == 80, "flags offset");
_Static_assert(offsetof(struct statfs, f_spare) == 88, "reserved offset");
#define CHECK(x) do { if (!(x)) { dprintf(2, "statfs line %d errno=%d\n", __LINE__, errno); _exit(1); } } while (0)
int main(void) {
    const char *name = "statfs-file";
    int fd = open(name, O_CREAT | O_TRUNC | O_RDWR | O_CLOEXEC, 0600);
    CHECK(fd >= 0);
    int path = open(name, O_PATH | O_CLOEXEC);
    CHECK(path >= 0);
    struct { uint64_t before; struct statfs value; uint64_t after; } result;
    memset(&result, 0xa5, sizeof(result));
    CHECK(syscall(SYS_statfs, name, &result.value) == 0);
    CHECK(result.before == UINT64_C(0xa5a5a5a5a5a5a5a5) && result.after == result.before);
    CHECK(result.value.f_bsize > 0 && result.value.f_frsize > 0 && result.value.f_namelen >= 255);
    CHECK(result.value.f_blocks > 0 && result.value.f_bavail > 0);
    CHECK(result.value.f_bavail <= result.value.f_bfree && result.value.f_bfree <= result.value.f_blocks);
    struct statfs descriptor;
    CHECK(syscall(SYS_fstatfs, fd, &descriptor) == 0);
    CHECK(descriptor.f_type == result.value.f_type && descriptor.f_bsize == result.value.f_bsize);
    CHECK(memcmp(&descriptor.f_fsid, &result.value.f_fsid, sizeof(descriptor.f_fsid)) == 0);
    CHECK(syscall(SYS_fstatfs, UINT64_C(0x100000000) | (unsigned)fd, &descriptor) == 0);
    CHECK(syscall(SYS_fstatfs, path, &descriptor) == 0);
    void *tagged = (void *)((uintptr_t)&descriptor | UINT64_C(0xab00000000000000));
    CHECK(syscall(SYS_statfs, name, tagged) == -1 && errno == EFAULT);
    CHECK(syscall(SYS_fstatfs, fd, tagged) == -1 && errno == EFAULT);
    CHECK(syscall(SYS_fstatfs, -1, &descriptor) == -1 && errno == EBADF);
    CHECK(syscall(SYS_statfs, "statfs-absent", &descriptor) == -1 && errno == ENOENT);
    CHECK(syscall(SYS_statfs, "/proc", &descriptor) == 0 && descriptor.f_type == 0x9fa0);
    struct statvfs libc;
    CHECK(statvfs(name, &libc) == 0 && libc.f_bavail > 0 && libc.f_frsize > 0);
    CHECK(fstatvfs(fd, &libc) == 0 && libc.f_namemax >= 255);
    CHECK(unlink(name) == 0);
    CHECK(syscall(SYS_fstatfs, fd, &descriptor) == 0);
    CHECK(close(path) == 0 && close(fd) == 0);
    CHECK(write(1, "statfs-amd64 ok\n", 16) == 16);
    return 0;
}
