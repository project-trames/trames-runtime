// SPDX-License-Identifier: GPL-3.0-or-later
#ifdef NDEBUG
#error This measurement requires active assertions.
#endif
#define _GNU_SOURCE
#include <assert.h>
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
  return t.tv_sec * 1000000000ull + t.tv_nsec;
}
static void clone_exact(char *p, char *dst, size_t n) {
  assert((char *)syscall(SYS_mremap, p, 0, n, MREMAP_MAYMOVE | MREMAP_FIXED,
                         dst) == dst);
}
static void measure(int mode, int reverse) {
  const size_t n = 64 << 20, window = 2 << 20, g = sysconf(_SC_PAGESIZE);
  char *data =
      mmap(0, n, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
  char *arena = mmap(0, n, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  assert(data != MAP_FAILED && arena != MAP_FAILED);
  uint64_t t = now();
  if (mode == 1) {
    assert(!mprotect(data, n, PROT_NONE));
    for (size_t j = 0; j < n; j += window)
      clone_exact(data + j, arena + j, window);
    assert(!mprotect(data, n, PROT_READ | PROT_WRITE));
  }
  for (size_t i = 0; i < n; i += g) {
    size_t j = reverse ? (n - g - i) : i;
    if (mode == 0)
      clone_exact(data + j, arena + j, g);
    if (mode == 1)
      assert(!mprotect(arena + j, g, PROT_READ | PROT_WRITE));
    if (mode == 2 && j % window == (reverse ? window - g : 0))
      clone_exact(data + j - j % window, arena + j - j % window, window);
    *(volatile unsigned char *)(arena + j) = (j / g) % 251 + 1;
  }
  uint64_t t1 = now();
  for (size_t i = 0; i < n; i += g)
    assert(*(volatile unsigned char *)(data + i) == (i / g) % 251 + 1);
  assert(!munmap(arena, n));
  uint64_t t2 = now();
  for (size_t i = 0; i < n; i += mode ? window : g)
    assert(!madvise(data + i, mode ? window : g, MADV_REMOVE));
  uint64_t t3 = now();
  assert(!munmap(data, n));
  printf("%d %d %.2f %.2f\n", mode, reverse, (t1 - t) * 1e-6, (t3 - t2) * 1e-6);
}
int main(void) {
  for (int i = 0; i < 8; i++)
    for (int j = 0; j < 3; j++)
      measure((i + j) % 3, i & 1);
  return 0;
}
