/* SPDX-License-Identifier: GPL-3.0-or-later */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/inotify.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <unistd.h>
#define CHECK(x) do { if (!(x)) { dprintf(2, "inotify line %d errno=%d\n", __LINE__, errno); _exit(1); } } while (0)
int main(void) {
    int legacy = syscall(SYS_inotify_init);
    CHECK(legacy >= 0 && fcntl(legacy, F_GETFD) == 0 && close(legacy) == 0);
    int fd = syscall(SYS_inotify_init1, UINT64_C(0x100000000) | IN_NONBLOCK | IN_CLOEXEC);
    CHECK(fd >= 0 && (fcntl(fd, F_GETFL) & O_NONBLOCK) && fcntl(fd, F_GETFD) == FD_CLOEXEC);
    CHECK(syscall(SYS_inotify_init1, 1) == -1 && errno == EINVAL);
    CHECK(mkdir("inotify-dir", 0700) == 0);
    const char *dir = "inotify-dir";
    CHECK(syscall(SYS_inotify_add_watch, fd, (uintptr_t)dir | UINT64_C(0xab00000000000000), IN_CREATE) == -1 && errno == EFAULT);
    int wd = syscall(SYS_inotify_add_watch, fd, dir, IN_CREATE | IN_MODIFY | IN_CLOSE_WRITE | IN_DELETE);
    CHECK(wd >= 0);
    int file = open("inotify-dir/value", O_CREAT | O_RDWR | O_CLOEXEC, 0600);
    CHECK(file >= 0 && write(file, "data", 4) == 4 && close(file) == 0);
    CHECK(unlink("inotify-dir/value") == 0);
    unsigned char bytes[4096];
    CHECK(read(fd, bytes, 1) == -1 && errno == EINVAL);
    unsigned seen = 0;
    ssize_t size;
    while ((size = read(fd, bytes, sizeof(bytes))) > 0) {
        for (size_t offset = 0; offset < (size_t)size;) {
            struct inotify_event event;
            CHECK(offset + sizeof(event) <= (size_t)size);
            memcpy(&event, bytes + offset, sizeof(event));
            CHECK(event.wd == wd && event.cookie == 0 && event.len > 0);
            CHECK(offset + sizeof(event) + event.len <= (size_t)size);
            CHECK(strcmp((char *)bytes + offset + sizeof(event), "value") == 0);
            seen |= event.mask;
            offset += sizeof(event) + event.len;
        }
    }
    CHECK(size == -1 && errno == EAGAIN);
    CHECK((seen & (IN_CREATE | IN_MODIFY | IN_CLOSE_WRITE | IN_DELETE)) == (IN_CREATE | IN_MODIFY | IN_CLOSE_WRITE | IN_DELETE));
    CHECK(syscall(SYS_inotify_rm_watch, fd, wd) == 0);
    size = read(fd, bytes, sizeof(bytes));
    CHECK(size == sizeof(struct inotify_event));
    struct inotify_event ignored;
    memcpy(&ignored, bytes, sizeof(ignored));
    CHECK(ignored.wd == wd && ignored.mask == IN_IGNORED && ignored.len == 0);
    CHECK(syscall(SYS_inotify_rm_watch, fd, wd) == -1 && errno == EINVAL);
    CHECK(close(fd) == 0 && rmdir(dir) == 0);
    CHECK(write(1, "inotify-amd64 ok\n", 17) == 17);
    return 0;
}
