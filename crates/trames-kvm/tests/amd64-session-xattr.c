/* SPDX-License-Identifier: GPL-3.0-or-later */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/xattr.h>
#include <unistd.h>
#define CHECK(x) do { if (!(x)) { dprintf(2, "xattr line %d errno=%d\n", __LINE__, errno); _exit(1); } } while (0)
static int listed(const char *bytes, size_t size, const char *name) {
    for (size_t offset = 0; offset < size;) {
        size_t len = strnlen(bytes + offset, size - offset);
        CHECK(len < size - offset);
        if (strcmp(bytes + offset, name) == 0) return 1;
        offset += len + 1;
    }
    return 0;
}
int main(void) {
    CHECK(mkdir("xattr-dir", 0700) == 0);
    const char *path = "xattr-dir/file", *name = "user.trames";
    int fd = open(path, O_CREAT | O_EXCL | O_RDWR | O_CLOEXEC, 0600);
    CHECK(fd >= 0);
    char value[] = {'a', 0, 'b'}, bytes[512];
    for (unsigned variant = 0; variant < 3; variant++) {
        uintptr_t target = variant == 2 ? (uintptr_t)fd | UINT64_C(0x100000000) : (uintptr_t)path;
        CHECK(syscall(SYS_setxattr + variant, target, name, value, sizeof(value), UINT64_C(0x100000000) | XATTR_CREATE) == 0);
        CHECK(syscall(SYS_setxattr + variant, target, name, value, sizeof(value), XATTR_CREATE) == -1 && errno == EEXIST);
        CHECK(syscall(SYS_getxattr + variant, target, name, NULL, 0) == sizeof(value));
        memset(bytes, '!', sizeof(bytes));
        CHECK(syscall(SYS_getxattr + variant, target, name, bytes, 2) == -1 && errno == ERANGE);
        CHECK(bytes[0] == '!' && bytes[1] == '!');
        CHECK(syscall(SYS_getxattr + variant, target, name, bytes, sizeof(bytes)) == sizeof(value));
        CHECK(memcmp(bytes, value, sizeof(value)) == 0 && bytes[3] == '!');
        ssize_t size = syscall(SYS_listxattr + variant, target, NULL, 0);
        CHECK(size > 0 && (size_t)size <= sizeof(bytes));
        CHECK(syscall(SYS_listxattr + variant, target, bytes, 1) == -1 && errno == ERANGE);
        CHECK(syscall(SYS_listxattr + variant, target, bytes, sizeof(bytes)) == size);
        CHECK(listed(bytes, size, name));
        CHECK(syscall(SYS_setxattr + variant, target, name, value, UINT64_C(0x100000003), 0) == -1 && errno == E2BIG);
        CHECK(syscall(SYS_setxattr + variant, target, name, value, sizeof(value), 4) == -1 && errno == EINVAL);
        CHECK(syscall(SYS_setxattr + variant, target, name, "", 0, XATTR_REPLACE) == 0);
        CHECK(syscall(SYS_getxattr + variant, target, name, NULL, 0) == 0);
        CHECK(syscall(SYS_removexattr + variant, target, name) == 0);
        CHECK(syscall(SYS_getxattr + variant, target, name, NULL, 0) == -1 && errno == ENODATA);
        CHECK(syscall(SYS_removexattr + variant, target, name) == -1 && errno == ENODATA);
        CHECK(syscall(SYS_setxattr + variant, target, name, value, sizeof(value), XATTR_REPLACE) == -1 && errno == ENODATA);
    }
    CHECK(symlink("file", "xattr-dir/link") == 0);
    CHECK(setxattr("xattr-dir/link", name, value, sizeof(value), 0) == 0);
    CHECK(fgetxattr(fd, name, bytes, sizeof(bytes)) == sizeof(value) && memcmp(bytes, value, sizeof(value)) == 0);
    CHECK(lgetxattr("xattr-dir/link", name, bytes, sizeof(bytes)) == -1 && errno == ENODATA);
    CHECK(lsetxattr("xattr-dir/link", name, value, sizeof(value), 0) == -1 && errno == EPERM);
    CHECK(lremovexattr("xattr-dir/link", name) == -1 && errno == EPERM);
    ssize_t size = llistxattr("xattr-dir/link", bytes, sizeof(bytes));
    CHECK(size >= 0 && !listed(bytes, size, name));
    const void *bad = (void *)((uintptr_t)value | UINT64_C(0xab00000000000000));
    CHECK(syscall(SYS_fgetxattr, fd, name, bad, sizeof(value)) == -1 && errno == EFAULT);
    CHECK(syscall(SYS_fsetxattr, fd, name, bad, sizeof(value), 0) == -1 && errno == EFAULT);
    CHECK(fgetxattr(-1, name, bytes, sizeof(bytes)) == -1 && errno == EBADF);
    int opath = open(path, O_PATH | O_CLOEXEC);
    CHECK(opath >= 0 && fgetxattr(opath, name, bytes, sizeof(bytes)) == -1 && errno == EBADF);
    CHECK(close(opath) == 0);
    CHECK(rename(path, "xattr-dir/moved") == 0);
    CHECK(getxattr(path, name, bytes, sizeof(bytes)) == -1 && errno == ENOENT);
    CHECK(unlink("xattr-dir/moved") == 0);
    CHECK(fgetxattr(fd, name, bytes, sizeof(bytes)) == sizeof(value) && memcmp(bytes, value, sizeof(value)) == 0);
    CHECK(fremovexattr(fd, name) == 0 && close(fd) == 0);
    CHECK(unlink("xattr-dir/link") == 0 && rmdir("xattr-dir") == 0);
    const char message[] = "xattr-amd64 ok\n";
    CHECK(write(1, message, sizeof(message) - 1) == sizeof(message) - 1);
    return 0;
}
