/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Compile against Linux UAPI, not host libc's larger userspace ucontext_t. */
#include <stddef.h>
#include <asm/signal.h>
#include <asm/sigcontext.h>
#include <asm/ucontext.h>
#include <asm/unistd.h>
#include <asm/siginfo.h>
#define OFFSET(type, field, n) _Static_assert(offsetof(struct type, field) == n, #type "." #field)
_Static_assert(sizeof(struct sigcontext) == 256, "sigcontext size");
_Static_assert(sizeof(struct ucontext) == 304, "kernel ucontext size");
_Static_assert(sizeof(struct _fpstate) == 512, "fxsave size");
_Static_assert(sizeof(stack_t) == 24, "stack_t size");
/* Android's sanitized UAPI renames the kernel structure, preserving layout. */
#ifdef _KERNEL_NSIG
#define raw_sigaction __kernel_sigaction
#else
#define raw_sigaction sigaction
#endif
_Static_assert(sizeof(struct raw_sigaction) == 32, "raw rt_sigaction size");
OFFSET(raw_sigaction,sa_flags,8); OFFSET(raw_sigaction,sa_restorer,16); OFFSET(raw_sigaction,sa_mask,24);
_Static_assert(sizeof(siginfo_t) == 128, "siginfo size");
_Static_assert(offsetof(siginfo_t, si_code) == 8, "si_code offset");
_Static_assert(offsetof(siginfo_t, si_addr) == 16, "si_addr offset");
_Static_assert(MINSIGSTKSZ == 2048, "altstack min");
_Static_assert(UC_SIGCONTEXT_SS == 2 && UC_STRICT_RESTORE_SS == 4, "uc flags");
OFFSET(ucontext, uc_stack, 16); OFFSET(ucontext, uc_mcontext, 40); OFFSET(ucontext, uc_sigmask, 296);
OFFSET(sigcontext,r8,0); OFFSET(sigcontext,r9,8); OFFSET(sigcontext,r10,16); OFFSET(sigcontext,r11,24);
OFFSET(sigcontext,r12,32); OFFSET(sigcontext,r13,40); OFFSET(sigcontext,r14,48); OFFSET(sigcontext,r15,56);
OFFSET(sigcontext,rdi,64); OFFSET(sigcontext,rsi,72); OFFSET(sigcontext,rbp,80); OFFSET(sigcontext,rbx,88);
OFFSET(sigcontext,rdx,96); OFFSET(sigcontext,rax,104); OFFSET(sigcontext,rcx,112); OFFSET(sigcontext,rsp,120);
OFFSET(sigcontext,rip,128); OFFSET(sigcontext,eflags,136); OFFSET(sigcontext,cs,144); OFFSET(sigcontext,ss,150);
OFFSET(sigcontext,err,152); OFFSET(sigcontext,trapno,160); OFFSET(sigcontext,oldmask,168); OFFSET(sigcontext,cr2,176);
OFFSET(sigcontext,fpstate,184); OFFSET(sigcontext,reserved1,192);
OFFSET(_fpstate,mxcsr,24); OFFSET(_fpstate,mxcsr_mask,28); OFFSET(_fpstate,st_space,32);
OFFSET(_fpstate,xmm_space,160); OFFSET(_fpstate,sw_reserved,464);
_Static_assert(__NR_rt_sigaction == 13 && __NR_rt_sigprocmask == 14 && __NR_rt_sigreturn == 15, "signal syscalls");
_Static_assert(__NR_rt_sigpending == 127 && __NR_sigaltstack == 131, "signal controls");
_Static_assert(__NR_clock_gettime == 228 && __NR_clock_getres == 229 && __NR_gettimeofday == 96 && __NR_time == 201, "vdso syscalls");
