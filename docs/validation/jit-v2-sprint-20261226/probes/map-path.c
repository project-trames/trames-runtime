// SPDX-License-Identifier: GPL-3.0-or-later
#ifdef NDEBUG
#error This measurement requires active assertions.
#endif
#define _GNU_SOURCE
#include <assert.h>
#include <fcntl.h>
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>
static uint64_t now(void) {
  struct timespec t;
  assert(!clock_gettime(CLOCK_MONOTONIC, &t));
  return (uint64_t)t.tv_sec * 1000000000ull + t.tv_nsec;
}
static size_t n = 48 << 20, g, window = 2 << 20;
static int fd, mode, count;
static pthread_barrier_t gate;
static char *data, *arena;
static void clone_exact(char *p, char *dst, size_t len) {
  assert((char *)syscall(SYS_mremap, p, 0, len, MREMAP_MAYMOVE | MREMAP_FIXED,
                         dst) == dst);
}
static void *touch(void *arg) {
  size_t a = (size_t)arg * n / count, b = a + n / count;
  pthread_barrier_wait(&gate);
  for (size_t j = a; j < b; j += g) {
    if (mode == 0)
      clone_exact(data + j, arena + j, g);
    if (mode == 1)
      assert(!mprotect(arena + j, g, PROT_READ | PROT_WRITE));
    if (mode == 2 || mode == 3)
      assert(mmap(arena + j, g, PROT_READ | PROT_WRITE,
                  MAP_SHARED | MAP_FIXED | (mode == 3 ? MAP_POPULATE : 0), fd,
                  j) == arena + j);
    *(volatile unsigned char *)(arena + j) = (j / g) % 251 + 1;
  }
  return NULL;
}
static void measure(void) {
  pthread_t workers[6];
  uint64_t t0 = now();
  if (mode >= 2) {
    fd = syscall(SYS_memfd_create, "jit-projection-sample", 3U);
    assert(fd >= 0 && !ftruncate(fd, n));
    assert(!fcntl(fd, F_ADD_SEALS, F_SEAL_GROW | F_SEAL_SHRINK | F_SEAL_SEAL));
  } else
    fd = -1;
  data = mmap(0, n, PROT_READ | PROT_WRITE,
              MAP_SHARED | (fd < 0 ? MAP_ANONYMOUS : 0), fd, 0);
  arena = mmap(0, n, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  assert(data != MAP_FAILED && arena != MAP_FAILED);
  if (mode == 1) {
    assert(!mprotect(data, n, PROT_NONE));
    for (size_t j = 0; j < n; j += window)
      clone_exact(data + j, arena + j, window);
    assert(!mprotect(data, n, PROT_READ | PROT_WRITE));
  }
  assert(!pthread_barrier_init(&gate, 0, count + 1));
  for (int i = 0; i < count; i++)
    assert(!pthread_create(&workers[i], 0, touch, (void *)(size_t)i));
  uint64_t t = now();
  pthread_barrier_wait(&gate);
  for (int i = 0; i < count; i++)
    assert(!pthread_join(workers[i], 0));
  uint64_t t1 = now();
  assert(!pthread_barrier_destroy(&gate));
  for (size_t i = 0; i < n; i += g)
    assert(*(volatile unsigned char *)(data + i) == (i / g) % 251 + 1);
  assert(!munmap(arena, n));
  uint64_t t2 = now();
  for (size_t i = 0; i < n; i += window)
    assert(!madvise(data + i, window, MADV_REMOVE));
  uint64_t t3 = now();
  assert(!munmap(data, n));
  if (fd >= 0)
    assert(!close(fd));
  printf("%d %d %.2f %.2f %.2f\n", mode, count, (t - t0) * 1e-6,
         (t1 - t) * 1e-6, (t3 - t2) * 1e-6);
  fflush(stdout);
}
int main(void) {
  g = sysconf(_SC_PAGESIZE);
  for (int i = 0; i < 8; i++)
    for (int j = 0; j < 4; j++) {
      mode = (i + j) % 4;
      for (int k = 0; k < 2; k++) {
        count = (k ^ (i & 1)) ? 6 : 1;
        measure();
      }
    }
  return 0;
}
