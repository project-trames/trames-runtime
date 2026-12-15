// SPDX-License-Identifier: GPL-3.0-or-later
// Build statically and run the same executable under Linux and Hosted.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/mman.h>
#include <sys/wait.h>
#include <unistd.h>

#define CHECK(x) do { if (!(x)) { fprintf(stderr, "line %d %s errno %d\n", __LINE__, #x, errno); _exit(1); } } while (0)

static void child_result(pid_t pid, int signal) {
    int status;
    CHECK(pid > 0 && waitpid(pid, &status, 0) == pid);
    if (signal)
        CHECK(WIFSIGNALED(status) && WTERMSIG(status) == signal);
    else
        CHECK(WIFEXITED(status) && !WEXITSTATUS(status));
}

static void expect_bus(char *p) {
    pid_t pid = fork();
    if (!pid)
        _exit(*(volatile unsigned char *)p);
    child_result(pid, SIGBUS);
}

static void *increment(void *p) {
    for (int i = 0; i < 64; ++i)
        __atomic_fetch_add((unsigned *)p, 1, __ATOMIC_RELAXED);
    return NULL;
}

int main(void) {
    const size_t len = 32UL << 30, page = 4096, far = len - page;
    const int rw = PROT_READ | PROT_WRITE;
    char *a = mmap(NULL, len, rw, MAP_SHARED | MAP_ANONYMOUS | MAP_NORESERVE, -1, 0);
    CHECK(a != MAP_FAILED);
    unsigned char present;
    CHECK(!mincore(a + far, page, &present) && !(present & 1));
    a[far] = 37;
    CHECK(!mincore(a + far, page, &present) && (present & 1));
    CHECK(!mprotect(a + page, len - 2 * page, PROT_READ));
    CHECK(!mprotect(a + page, len - 2 * page, rw));
    char *b = mremap(a, 0, len, MREMAP_MAYMOVE);
    CHECK(b != MAP_FAILED && b[far] == 37);
    pid_t pid = fork();
    if (!pid) {
        a[len / 2] = 42;
        b[far] += 1;
        _exit(0);
    }
    child_result(pid, 0);
    CHECK(b[len / 2] == 42 && a[far] == 38);
    CHECK(!madvise(a, len, MADV_DONTNEED) && a[far] == 38);
    pthread_t threads[4];
    for (int i = 0; i < 4; ++i)
        CHECK(!pthread_create(&threads[i], NULL, increment, (i % 2 ? a : b) + len / 4));
    for (int i = 0; i < 4; ++i)
        CHECK(!pthread_join(threads[i], NULL));
    CHECK(*(unsigned *)(a + len / 4) == 256);
    CHECK(!munmap(b, len));
    a = mremap(a, len, len + page, MREMAP_MAYMOVE);
    CHECK(a != MAP_FAILED && a[far] == 38);
    expect_bus(a + len);
    CHECK(!munmap(a, len + page));
    puts("shared anonymous ok");
    fflush(stdout);

    int fd = memfd_create("sparse", MFD_ALLOW_SEALING);
    CHECK(fd >= 0 && !ftruncate(fd, len));
    a = mmap(NULL, len, rw, MAP_SHARED, fd, 0);
    b = mmap(NULL, len, rw, MAP_PRIVATE | MAP_NORESERVE, fd, 0);
    CHECK(a != MAP_FAILED && b != MAP_FAILED);
    a[far] = 19;
    CHECK(b[far] == 19);
    b[far] = 20;
    CHECK(a[far] == 19 && b[far] == 20);
    CHECK(!msync(a, len, MS_SYNC));
    char v;
    CHECK(pread(fd, &v, 1, far) == 1 && v == 19);
    CHECK(!madvise(b, len, MADV_DONTNEED) && b[far] == 19);
    CHECK(!ftruncate(fd, page));
    expect_bus(a + far);
    CHECK(!ftruncate(fd, len));
    CHECK(!fcntl(fd, F_ADD_SEALS, F_SEAL_FUTURE_WRITE));
    CHECK(mmap(NULL, len, rw, MAP_SHARED, fd, 0) == MAP_FAILED && errno == EPERM);
    CHECK(!close(fd));
    CHECK(a[far] == 0 && b[far] == 0);
    char *dest = mmap(NULL, len, PROT_NONE, MAP_ANONYMOUS | MAP_PRIVATE, -1, 0);
    CHECK(dest != MAP_FAILED);
    CHECK(mremap(a, len, len, MREMAP_FIXED | MREMAP_MAYMOVE, dest) == dest);
    dest[len / 2] = 43;
    CHECK(b[len / 2] == 43);
    CHECK(!munmap(dest, len) && !munmap(b, len));
    puts("file shared private ok");
    return 0;
}
