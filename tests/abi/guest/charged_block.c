// SPDX-License-Identifier: GPL-3.0-or-later
// Run unchanged on native Linux, Guest and Hosted with a finite budget.
#define _GNU_SOURCE
#include <assert.h>
#include <sys/mman.h>
#include <sys/wait.h>
#include <unistd.h>

enum { PAGE = 4096, BLOCK = 2 << 20, SIZE = 8 * BLOCK };
#define ANON (MAP_PRIVATE | MAP_ANONYMOUS)
#define RW (PROT_READ | PROT_WRITE)

int main(void) {
    // Select an aligned interior span without replacing any existing VMA.
    unsigned char *mapping = mmap(NULL, SIZE + BLOCK, RW, ANON, -1, 0);
    assert(mapping != MAP_FAILED);
    unsigned long pad = -(unsigned long)mapping & (BLOCK - 1);
    volatile unsigned char *p = mapping + pad;
    for (unsigned i = 0; i < SIZE; i += PAGE)
        p[i] = (i / PAGE) % 251;

    unsigned char *one = mapping + pad + BLOCK + PAGE;
    assert(mprotect(one, PAGE, PROT_READ) == 0);
    for (unsigned i = 0; i < SIZE; i += PAGE)
        assert(p[i] == (i / PAGE) % 251);
    assert(mprotect(one, PAGE, RW) == 0);
    *one = 222;

    unsigned char *hole = one + 2 * BLOCK;
    assert(munmap(hole, PAGE) == 0);
    assert(mmap(hole, PAGE, RW, ANON | MAP_FIXED, -1, 0) == hole);
    assert(*hole == 0);
    *hole = 77;

    pid_t child = fork();
    assert(child >= 0);
    if (child == 0) {
        for (unsigned i = 0; i < SIZE; i += PAGE)
            p[i] = 255;
        _exit(0);
    }
    int status;
    assert(waitpid(child, &status, 0) == child && status == 0);
    for (unsigned i = 0; i < SIZE; i += PAGE) {
        unsigned expected = p + i == one ? 222 : p + i == hole ? 77 : (i / PAGE) % 251;
        assert(p[i] == expected);
    }
    assert(munmap(mapping, SIZE + BLOCK) == 0);
    return 0;
}
