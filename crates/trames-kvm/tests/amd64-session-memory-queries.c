/* SPDX-License-Identifier: GPL-3.0-or-later */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>
#define CHECK(x) do { if (!(x)) { dprintf(2, "memory-queries line %d errno=%d\n", __LINE__, errno); _exit(1); } } while (0)
int main(void) {
    unsigned char *p = mmap(NULL, 8192, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    CHECK(p != MAP_FAILED);
    p[0] = 73;
    unsigned char bits[2] = {0xa5, 0xa5};
    CHECK(mincore(p, 8192, bits) == 0 && (bits[0] & 1) && !(bits[1] & 1));
    CHECK(madvise(p, 8192, MADV_NORMAL) == 0);
    CHECK(madvise(p, 8192, MADV_HUGEPAGE) == 0);
    CHECK(madvise(p, 8192, MADV_NOHUGEPAGE) == 0);
    CHECK(madvise(p, 8192, MADV_DONTDUMP) == 0);
    CHECK(madvise(p, 8192, MADV_DODUMP) == 0);
    CHECK(syscall(SYS_msync, p, 4096, UINT64_C(0x100000004)) == 0);
    CHECK(msync(p + 1, 4096, MS_SYNC) == -1 && errno == EINVAL);
    CHECK(msync(p, 4096, MS_SYNC | MS_ASYNC) == -1 && errno == EINVAL);
    CHECK(mlock(p, 4096) == 0);
    CHECK(msync(p, 4096, MS_SYNC | MS_INVALIDATE) == -1 && errno == EBUSY);
    CHECK(munlock(p, 4096) == 0);
    void *bad = (void *)((uintptr_t)p | UINT64_C(0xab00000000000000));
    CHECK(msync(bad, 4096, MS_SYNC) == -1 && errno == ENOMEM);
    CHECK(mincore(bad, 4096, bits) == -1 && errno == ENOMEM);
    CHECK(madvise(bad, 4096, MADV_NORMAL) == -1 && errno == ENOMEM);
    CHECK(madvise(bad, 4096, MADV_DONTNEED) == -1 && errno == ENOMEM);
    CHECK(madvise(bad, 4096, MADV_DONTDUMP) == -1 && errno == ENOMEM);
    CHECK(p[0] == 73);
    CHECK(madvise(p, 8192, MADV_DONTFORK) == 0);
    pid_t child = fork();
    CHECK(child >= 0);
    if (!child) {
        CHECK(mincore(p, 4096, bits) == -1 && errno == ENOMEM);
        _exit(0);
    }
    int status;
    CHECK(waitpid(child, &status, 0) == child && WIFEXITED(status) && WEXITSTATUS(status) == 0);
    CHECK(p[0] == 73 && madvise(p, 8192, MADV_DOFORK) == 0);
    CHECK(madvise(p, 4096, MADV_DONTNEED) == 0 && p[0] == 0);
    CHECK(munmap(p, 8192) == 0);
    int fd = open("memory-writeback", O_CREAT | O_TRUNC | O_RDWR | O_CLOEXEC, 0600);
    CHECK(fd >= 0 && ftruncate(fd, 4096) == 0);
    p = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    CHECK(p != MAP_FAILED);
    memcpy(p + 17, "shared", 6);
    CHECK(msync(p, 4096, MS_SYNC) == 0);
    char data[6];
    CHECK(pread(fd, data, 6, 17) == 6 && memcmp(data, "shared", 6) == 0);
    unsigned char *private = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd, 0);
    CHECK(private != MAP_FAILED);
    memcpy(private + 17, "cow!!!", 6);
    CHECK(msync(private, 4096, MS_SYNC) == 0);
    CHECK(pread(fd, data, 6, 17) == 6 && memcmp(data, "shared", 6) == 0);
    CHECK(munmap(private, 4096) == 0 && munmap(p, 4096) == 0);
    CHECK(close(fd) == 0 && unlink("memory-writeback") == 0);
    const char message[] = "memory-queries-amd64 ok\n";
    CHECK(write(1, message, sizeof(message) - 1) == sizeof(message) - 1);
    return 0;
}
