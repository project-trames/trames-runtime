/* SPDX-License-Identifier: GPL-3.0-or-later */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <unistd.h>
#define CHECK(x) do { if (!(x)) { dprintf(2, "allocation line %d errno=%d\n", __LINE__, errno); _exit(1); } } while (0)
static off_t size(int fd) { struct stat st; CHECK(fstat(fd, &st) == 0); return st.st_size; }
int main(void) {
    int fd = open("allocated-file", O_CREAT | O_EXCL | O_RDWR | O_CLOEXEC, 0600);
    CHECK(fd >= 0 && write(fd, "seed", 4) == 4);
    /* Matches journald's allocate-before-MAP_SHARED seqnum path. */
    CHECK(posix_fallocate(fd, 0, 4096) == 0 && size(fd) == 4096);
    CHECK(lseek(fd, 0, SEEK_CUR) == 4);
    unsigned char *p = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    CHECK(p != MAP_FAILED && memcmp(p, "seed", 4) == 0);
    for (unsigned i = 4; i < 4096; ++i) CHECK(p[i] == 0);
    p[8] = 73;
    CHECK(msync(p, 4096, MS_SYNC) == 0);
    unsigned char byte;
    CHECK(pread(fd, &byte, 1, 8) == 1 && byte == 73);
    CHECK(syscall(SYS_fallocate, fd, UINT64_C(0x100000001), 4096, 4096) == 0);
    CHECK(size(fd) == 4096 && lseek(fd, 0, SEEK_CUR) == 4);
    CHECK(syscall(SYS_fallocate, fd, UINT64_C(0x100000000), 4096, 4096) == 0);
    CHECK(size(fd) == 8192 && p[8] == 73 && memcmp(p, "seed", 4) == 0);
    CHECK(pread(fd, &byte, 1, 8191) == 1 && byte == 0);
    /* Allocating inside EOF must not discard later allocations or mapped data. */
    CHECK(fallocate(fd, 0, 0, 1) == 0 && size(fd) == 8192 && p[8] == 73);
    CHECK(fallocate(fd, 0, 0, 0) == -1 && errno == EINVAL);
    CHECK(fallocate(fd, 0, -1, 1) == -1 && errno == EINVAL);
    CHECK(fallocate(fd, 0, INT64_MAX, 1) == -1 && errno == EFBIG);
    CHECK(fallocate(fd, 0x40000000, 0, 4096) == -1 && errno == EOPNOTSUPP);
    int ro = open("allocated-file", O_RDONLY | O_CLOEXEC);
    CHECK(ro >= 0 && fallocate(ro, 0, 0, 4096) == -1 && errno == EBADF);
    CHECK(close(ro) == 0);
    int pipefd[2];
    CHECK(pipe(pipefd) == 0);
    CHECK(fallocate(pipefd[1], 0, 0, 4096) == -1 && errno == ESPIPE);
    CHECK(close(pipefd[0]) == 0 && close(pipefd[1]) == 0);
    CHECK(munmap(p, 4096) == 0 && close(fd) == 0 && unlink("allocated-file") == 0);
    const char message[] = "allocation-amd64 ok\n";
    CHECK(write(1, message, sizeof(message) - 1) == sizeof(message) - 1);
    return 0;
}
