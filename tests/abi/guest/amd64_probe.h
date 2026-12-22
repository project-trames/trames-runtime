// SPDX-License-Identifier: GPL-3.0-or-later
// Numbers in the shared freestanding probes use Linux asm-generic.
// Bind constants at compile time so an unmapped syscall fails the build.
enum {
    nr_0 = 206, nr_1 = 207, // io_setup, io_destroy
    nr_17 = 79, nr_34 = 258, nr_35 = 263, nr_38 = 264, // getcwd, mkdirat, unlinkat, renameat
    nr_39 = 166, nr_40 = 165, nr_50 = 81, // umount2, mount, fchdir
    nr_19 = 290, nr_20 = 291, nr_21 = 233, nr_22 = 281, // eventfd2, epoll
    nr_23 = 32, nr_25 = 72, nr_29 = 16, nr_33 = 259, // dup, fcntl, ioctl, mknodat
    nr_30 = 251, nr_31 = 252, // ioprio_set, ioprio_get
    nr_44 = 138, nr_56 = 257, nr_57 = 3, nr_59 = 293, // fstatfs, openat, close, pipe2
    nr_62 = 8, nr_63 = 0, nr_64 = 1, nr_65 = 19, nr_66 = 20, nr_67 = 17,
    nr_61 = 217, nr_68 = 18, nr_74 = 289, nr_79 = 262,
    nr_71 = 40, nr_285 = 326, // sendfile, copy_file_range
    nr_73 = 271, nr_76 = 275, nr_77 = 276, nr_78 = 267, // ppoll, splice, tee, readlinkat
    nr_82 = 74, nr_267 = 306, // fsync, syncfs
    nr_46 = 77, nr_47 = 285, // ftruncate, fallocate
    nr_80 = 5, nr_84 = 277, nr_93 = 60, nr_101 = 35, // fstat, sync_file_range, exit, nanosleep
    nr_99 = 273, // set_robust_list
    nr_94 = 231, nr_95 = 247, nr_97 = 272, nr_98 = 202, // exit_group, waitid, unshare, futex
    nr_102 = 36, nr_103 = 38, // getitimer, setitimer
    nr_107 = 222, nr_110 = 223, nr_111 = 226, // timer_create, timer_settime, timer_delete
    nr_113 = 228, nr_115 = 230, nr_117 = 101, // clock_gettime, clock_nanosleep, ptrace
    nr_118 = 142, nr_119 = 144, nr_120 = 145, nr_121 = 143,
    nr_122 = 203, nr_123 = 204, nr_124 = 24, // sched_setaffinity, sched_getaffinity, sched_yield
    nr_125 = 146, nr_126 = 147, nr_127 = 148,
    nr_131 = 234, nr_136 = 127, nr_137 = 128, // tgkill, rt_sigpending, rt_sigtimedwait
    nr_140 = 141, nr_141 = 140, nr_146 = 105, nr_154 = 109,
    nr_160 = 63, nr_164 = 160, nr_166 = 95, nr_173 = 110, nr_178 = 186,
    nr_167 = 157, nr_277 = 317, // prctl, seccomp
    nr_194 = 29, nr_195 = 31, nr_196 = 30, nr_197 = 67, // SysV shmem
    nr_228 = 149, nr_229 = 150, nr_230 = 151, nr_231 = 152, nr_284 = 325,
    nr_235 = 237, // mbind
    nr_168 = 309, // getcpu
    nr_179 = 99, // sysinfo
    nr_129 = 62, nr_134 = 13, nr_135 = 14, nr_172 = 39, // kill, rt_sigaction, rt_sigprocmask, getpid
    nr_198 = 41, nr_199 = 53, nr_200 = 49, nr_201 = 50, nr_202 = 43, nr_203 = 42, nr_204 = 51,
    nr_205 = 52, nr_206 = 44, nr_207 = 45, nr_208 = 54, nr_209 = 55, nr_210 = 48,
    nr_242 = 288, nr_243 = 299, nr_269 = 307, // accept4, recvmmsg, sendmmsg
    nr_211 = 46, nr_212 = 47, // sendmsg, recvmsg
    nr_219 = 250, // keyctl
    nr_214 = 12, nr_215 = 11, nr_216 = 25, // brk, munmap, mremap
    nr_220 = 56, nr_222 = 9, nr_226 = 10, nr_227 = 26, nr_232 = 27, nr_233 = 28,
    nr_221 = 59, nr_274 = 314, nr_275 = 315, // execve, sched_setattr, sched_getattr
    nr_260 = 61, nr_261 = 302, nr_278 = 318, nr_279 = 319, // wait4, prlimit64, getrandom, memfd_create
    nr_43 = 137, nr_291 = 332, // statfs, statx
    nr_100 = 100, nr_132 = 131, nr_165 = 98, nr_169 = 96, // times, sigaltstack, getrusage, gettimeofday
    nr_282 = 323, // userfaultfd
    nr_425 = 425, nr_426 = 426, nr_427 = 427, nr_435 = 435, nr_437 = 437,
    nr_428 = 428, nr_429 = 429, nr_430 = 430, nr_431 = 431, // open_tree through fsconfig
    nr_432 = 432, nr_433 = 433, nr_442 = 442, // fsmount, fspick, mount_setattr
    nr_424 = 424, nr_434 = 434, nr_438 = 438, // pidfds
};
static inline long amd64_call(long n, word a, word b, word c, word d, word e, word f) {
    register word r10 asm("r10") = d, r8 asm("r8") = e, r9 asm("r9") = f;
    asm volatile("syscall" : "+a"(n)
                 : "D"(a), "S"(b), "d"(c), "r"(r10), "r"(r8), "r"(r9)
                 : "rcx", "r11", "memory", "cc");
    return n;
}
#define svc(n,...) amd64_call(nr_##n,__VA_ARGS__)
extern void restore_rt(void);
