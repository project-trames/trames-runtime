/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Compile-only Linux UAPI oracle. No guest or host process is created. */
#include <stddef.h>
#include <asm/unistd.h>
#include <linux/sched.h>
#if !defined(__x86_64__) || defined(__ILP32__)
#error This oracle requires x86-64 LP64
#endif
_Static_assert(__NR_clone == 56 && __NR_fork == 57 && __NR_vfork == 58, "legacy syscall numbers");
_Static_assert(__NR_clone3 == 435, "clone3 syscall number");
_Static_assert(CLONE_PIDFD == 0x1000 && CLONE_SETTLS == 0x80000, "task flags");
_Static_assert(CLONE_PARENT_SETTID == 0x100000 && CLONE_CHILD_SETTID == 0x1000000, "tid flags");
_Static_assert(CLONE_CHILD_CLEARTID == 0x200000, "clear tid flag");
_Static_assert(CLONE_CLEAR_SIGHAND == (1ULL << 32), "clear sighand flag");
_Static_assert(CLONE_INTO_CGROUP == (1ULL << 33), "cgroup flag");
_Static_assert(CLONE_ARGS_SIZE_VER0 == 64 && CLONE_ARGS_SIZE_VER1 == 80 && CLONE_ARGS_SIZE_VER2 == 88, "versions");
_Static_assert(sizeof(struct clone_args) == 88, "clone_args size");
#define FIELD(name, offset) _Static_assert(offsetof(struct clone_args, name) == offset, #name)
FIELD(flags, 0); FIELD(pidfd, 8); FIELD(child_tid, 16); FIELD(parent_tid, 24);
FIELD(exit_signal, 32); FIELD(stack, 40); FIELD(stack_size, 48); FIELD(tls, 56);
FIELD(set_tid, 64); FIELD(set_tid_size, 72); FIELD(cgroup, 80);
