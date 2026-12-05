/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Compile-only Linux UAPI oracle for LP64 mapping and task TLS calls. */
#include <asm/unistd.h>
#include <asm/prctl.h>
#include <linux/mman.h>
_Static_assert(__NR_arch_prctl == 158, "arch_prctl");
_Static_assert(ARCH_SET_GS == 0x1001 && ARCH_SET_FS == 0x1002, "set TLS");
_Static_assert(ARCH_GET_FS == 0x1003 && ARCH_GET_GS == 0x1004, "get TLS");
_Static_assert(__NR_mmap == 9 && __NR_mprotect == 10 && __NR_munmap == 11 && __NR_brk == 12 && __NR_mremap == 25, "mapping syscalls");
_Static_assert(MAP_PRIVATE == 2 && MAP_SHARED == 1 && MAP_ANONYMOUS == 0x20, "mapping type");
_Static_assert(MAP_32BIT == 0x40 && MAP_FIXED == 0x10 && MAP_FIXED_NOREPLACE == 0x100000, "placement");
_Static_assert(PROT_READ == 1 && PROT_WRITE == 2 && PROT_EXEC == 4 && PROT_NONE == 0, "permissions");
_Static_assert(MREMAP_MAYMOVE == 1 && MREMAP_FIXED == 2, "remap flags");
