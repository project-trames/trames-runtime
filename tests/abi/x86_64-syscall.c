/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Compile-only oracle against real Linux UAPI headers, independent of host libc. */
#include <stddef.h>
#include <asm/unistd.h>
#include <asm/stat.h>
#include <asm/fcntl.h>
#include <linux/audit.h>
#if !defined(__x86_64__) || defined(__ILP32__)
#error This oracle requires x86-64 LP64
#endif
#define NR(name, value) _Static_assert(__NR_##name == value, #name)
NR(read, 0); NR(write, 1); NR(open, 2); NR(close, 3);
NR(stat, 4); NR(fstat, 5); NR(lstat, 6); NR(lseek, 8);
NR(pread64, 17); NR(pwrite64, 18); NR(readv, 19); NR(writev, 20);
NR(access, 21); NR(pipe, 22); NR(dup, 32); NR(dup2, 33);
NR(exit, 60); NR(fcntl, 72); NR(fsync, 74); NR(fdatasync, 75);
NR(truncate, 76); NR(ftruncate, 77); NR(creat, 85); NR(readlink, 89);
NR(umask, 95); NR(getdents64, 217); NR(exit_group, 231);
NR(openat, 257); NR(newfstatat, 262); NR(readlinkat, 267);
NR(faccessat, 269); NR(dup3, 292); NR(pipe2, 293);
NR(getrandom, 318); NR(faccessat2, 439);
_Static_assert(AUDIT_ARCH_X86_64 == 0xc000003e, "audit arch");
_Static_assert(O_DIRECT == 0x4000, "direct");
_Static_assert(O_LARGEFILE == 0x8000, "largefile kernel flag");
_Static_assert(O_DIRECTORY == 0x10000, "directory");
_Static_assert(O_NOFOLLOW == 0x20000, "nofollow");
_Static_assert(O_TMPFILE == 0x410000, "tmpfile");
_Static_assert(O_CLOEXEC == 0x80000 && O_NONBLOCK == 0x800, "shared flags");
_Static_assert(sizeof(struct stat) == 144, "stat size");
#define FIELD(name, offset, size) \
    _Static_assert(offsetof(struct stat, name) == offset, #name " offset"); \
    _Static_assert(sizeof(((struct stat *)0)->name) == size, #name " size")
FIELD(st_dev, 0, 8); FIELD(st_ino, 8, 8); FIELD(st_nlink, 16, 8);
FIELD(st_mode, 24, 4); FIELD(st_uid, 28, 4); FIELD(st_gid, 32, 4);
FIELD(st_rdev, 40, 8); FIELD(st_size, 48, 8); FIELD(st_blksize, 56, 8);
FIELD(st_blocks, 64, 8); FIELD(st_atime, 72, 8); FIELD(st_atime_nsec, 80, 8);
FIELD(st_mtime, 88, 8); FIELD(st_mtime_nsec, 96, 8);
FIELD(st_ctime, 104, 8); FIELD(st_ctime_nsec, 112, 8);
