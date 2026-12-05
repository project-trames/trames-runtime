// SPDX-License-Identifier: GPL-3.0-or-later
// Explicit LP64 variadic arguments: verify the full flags word independently.
#include <errno.h>
#include <stdio.h>
#include <sys/syscall.h>
#include <unistd.h>
int main(void) {
    for (unsigned long flags = 0; flags <= 1; ++flags) {
        errno = 0;
        long r = syscall(SYS_process_vm_readv, (long)getpid(), 0UL, 0UL, 0UL, 0UL,
                         flags ? 0x400000000000UL : 0UL);
        if ((!flags && r != 0) || (flags && (r != -1 || errno != EINVAL))) return 1;
    }
    puts("process-vm-flags: native LP64 zero succeeds; nonzero high flags rejected");
    return 0;
}
