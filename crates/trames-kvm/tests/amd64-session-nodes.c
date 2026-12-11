/* SPDX-License-Identifier: GPL-3.0-or-later */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>
#define CHECK(x) do { if (!(x)) { dprintf(2, "nodes line %d errno=%d\n", __LINE__, errno); _exit(1); } } while (0)
int main(void) {
    umask(0077);
    CHECK(mkdir("nodes-dir", 0700) == 0);
    int dir = open("nodes-dir", O_RDONLY | O_DIRECTORY | O_CLOEXEC);
    CHECK(dir >= 0);
    CHECK(syscall(SYS_mknod, "nodes-dir/legacy", UINT64_C(0x100000000) | S_IFIFO | 0666, UINT64_MAX) == 0);
    CHECK(syscall(SYS_mknodat, dir, "relative", UINT64_C(0x100000000) | S_IFIFO | 0666, UINT64_MAX) == 0);
    struct stat st;
    CHECK(fstatat(dir, "relative", &st, 0) == 0 && S_ISFIFO(st.st_mode) && (st.st_mode & 0777) == 0600);
    CHECK(syscall(SYS_mknodat, dir, "relative", S_IFIFO | 0600, 0) == -1 && errno == EEXIST);
    const char *name = "bad";
    void *bad = (void *)((uintptr_t)name | UINT64_C(0xab00000000000000));
    CHECK(syscall(SYS_mknod, bad, S_IFIFO | 0600, 0) == -1 && errno == EFAULT);
    CHECK(syscall(SYS_mknodat, dir, bad, S_IFIFO | 0600, 0) == -1 && errno == EFAULT);
    CHECK(syscall(SYS_mknodat, -1, "bad", S_IFIFO | 0600, 0) == -1 && errno == EBADF);
    CHECK(syscall(SYS_mknodat, dir, "bad", S_IFDIR | 0700, 0) == -1 && errno == EPERM);
    CHECK(mknodat(dir, "regular", S_IFREG | 0600, 0) == 0);
    int regular = openat(dir, "regular", O_RDWR | O_CLOEXEC);
    CHECK(regular >= 0 && fstat(regular, &st) == 0 && S_ISREG(st.st_mode));
    CHECK(syscall(SYS_mknodat, regular, "bad", S_IFIFO | 0600, 0) == -1 && errno == ENOTDIR);
    CHECK(close(regular) == 0);
    int fifo = open("nodes-dir/legacy", O_RDWR | O_NONBLOCK | O_CLOEXEC);
    CHECK(fifo >= 0);
    char bytes[5];
    CHECK(read(fifo, bytes, sizeof(bytes)) == -1 && errno == EAGAIN);
    pid_t child = fork();
    CHECK(child >= 0);
    if (child == 0) { CHECK(write(fifo, "hello", 5) == 5); _exit(0); }
    int status;
    CHECK(waitpid(child, &status, 0) == child && WIFEXITED(status) && WEXITSTATUS(status) == 0);
    CHECK(read(fifo, bytes, sizeof(bytes)) == 5 && memcmp(bytes, "hello", 5) == 0);
    CHECK(unlink("nodes-dir/legacy") == 0);
    CHECK(write(fifo, "alive", 5) == 5 && read(fifo, bytes, 5) == 5 && memcmp(bytes, "alive", 5) == 0);
    CHECK(close(fifo) == 0);
    CHECK(unlinkat(dir, "relative", 0) == 0 && unlinkat(dir, "regular", 0) == 0);
    CHECK(close(dir) == 0 && rmdir("nodes-dir") == 0);
    const char message[] = "nodes-amd64 ok\n";
    CHECK(write(1, message, sizeof(message) - 1) == sizeof(message) - 1);
    return 0;
}
