// SPDX-License-Identifier: GPL-3.0-or-later
//! Native LP64 entry to the existing shared task/resource operations. Raw
//! identities stay in SyscallEntry and the CPU; handler IDs never replace them.
//! Number references: Linux v6.14 syscall_64.tbl and asm-generic/unistd.h.
use super::*;

/// Shared resource operation, after entry policy. These IDs are not a guest ABI.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SessionCall {
    pub number: u32,
    pub args: [u64; 6],
}
impl SessionCall {
    pub const WIRE: u32 = u32::MAX;
    pub const ARCH_PRCTL: u32 = u32::MAX - 1;
    /// Internal scalar ITIMER_REAL exchange; never a guest syscall number.
    pub const ALARM: u32 = u32::MAX - 2;
}
pub trait SessionSyscallAbi: LinuxSyscallAbi {
    fn session_call(entry: SyscallEntry<Self>) -> SessionCall;

    /// Wire-only status commands may use the retained descriptor after entry
    /// policy. Keep the raw register bank for tracing and any cold fallback.
    fn wire_status(
        _entry: SyscallEntry<Self>,
        _invoke: impl FnOnce([u64; 6]) -> Option<Result<u64, Errno>>,
    ) -> Option<Result<u64, Errno>> {
        None
    }
    fn dispatch_session(
        linux: &mut Linux,
        task: u32,
        entry: SyscallEntry<Self>,
        memory: &mut Memory,
        io: &mut impl crate::execution_io::Output,
    ) -> SyscallReturn;
}
impl SessionSyscallAbi for Aarch64Abi {
    #[inline(always)]
    fn session_call(entry: SyscallEntry<Self>) -> SessionCall {
        SessionCall {
            number: entry.dispatch_number(),
            args: entry.args,
        }
    }
    #[inline(always)]
    fn dispatch_session(
        linux: &mut Linux,
        task: u32,
        entry: SyscallEntry<Self>,
        memory: &mut Memory,
        io: &mut impl crate::execution_io::Output,
    ) -> SyscallReturn {
        Self::dispatch(linux, task, entry, memory, io, false)
    }
}
impl SessionSyscallAbi for X86_64Abi {
    #[inline]
    fn wire_status(
        entry: SyscallEntry<Self>,
        invoke: impl FnOnce([u64; 6]) -> Option<Result<u64, Errno>>,
    ) -> Option<Result<u64, Errno>> {
        if entry.dispatch_number() != 72 || !matches!(entry.args[1] as u32, 3 | 4) {
            return None;
        }
        let args = fcntl_args(entry.args);
        Some(invoke(args)?.map(|value| fcntl_result(args[1], value)))
    }

    #[inline(always)]
    fn session_call(entry: SyscallEntry<Self>) -> SessionCall {
        let mut args = entry.args;
        let number = match entry.dispatch_number() {
            7 => {
                // The shared pollfd wait accepts a scalar millisecond timeout
                // as well as ppoll's pointer. No guest scratch buffer is used.
                args = [
                    args[0],
                    args[1],
                    args[2] as i32 as i64 as u64,
                    0,
                    0,
                    crate::event_wait::POLL_MILLISECONDS,
                ];
                73
            }
            23 => {
                args[0] = u64::from(args[0] as u32) | (1 << 63);
                args[5] = 0;
                72 // select: timeval, no temporary signal mask
            }
            34 => {
                args = [0, 8, 0, 0, 0, 1];
                133 // pause: retain the existing mask
            }
            78 => {
                args[3] = 1;
                61 // old LP64 linux_dirent
            }
            217 => {
                args[3] = 0;
                61
            }
            132 | 235 | 261 => {
                let raw = entry.dispatch_number();
                args = if raw == 261 {
                    [args[0], args[1], args[2], 0, 2, 0]
                } else {
                    [
                        trames_vfs::AT_FDCWD as i64 as u64,
                        args[0],
                        args[1],
                        0,
                        if raw == 132 { 1 } else { 2 },
                        0,
                    ]
                };
                88 // utime / utimes / futimesat: import once into shared Times
            }
            282 => {
                args[3] = 0;
                74
            }
            284 => {
                args[1] = 0;
                19
            }
            21 | 83 | 84 | 87 | 89 | 90 => {
                let raw = entry.dispatch_number();
                args = [
                    trames_vfs::AT_FDCWD as i64 as u64,
                    args[0],
                    if raw == 84 {
                        0x200
                    } else if raw == 87 {
                        0
                    } else {
                        args[1]
                    },
                    if raw == 89 { args[2] } else { 0 },
                    0,
                    0,
                ];
                match raw {
                    21 => 48,
                    83 => 34,
                    84 | 87 => 35,
                    89 => 78,
                    _ => 53,
                }
            }
            82 | 86 => {
                args = [
                    trames_vfs::AT_FDCWD as i64 as u64,
                    args[0],
                    trames_vfs::AT_FDCWD as i64 as u64,
                    args[1],
                    0,
                    0,
                ];
                if entry.dispatch_number() == 82 {
                    38
                } else {
                    37
                }
            }
            88 => {
                args = [
                    args[0],
                    trames_vfs::AT_FDCWD as i64 as u64,
                    args[1],
                    0,
                    0,
                    0,
                ];
                36
            }
            92 | 94 => {
                args = [
                    trames_vfs::AT_FDCWD as i64 as u64,
                    args[0],
                    args[1],
                    args[2],
                    if entry.dispatch_number() == 94 {
                        0x100
                    } else {
                        0
                    },
                    0,
                ];
                54
            }
            109 => 154, // setpgid
            111 => {
                args = [0; 6];
                155
            } // getpgrp -> getpgid(0)
            112 => 157, // setsid
            121 => 155, // getpgid
            124 => 156, // getsid
            267 => 78,  // readlinkat
            4 | 6 => {
                args = [
                    trames_vfs::AT_FDCWD as i64 as u64,
                    args[0],
                    args[1],
                    if entry.dispatch_number() == 6 {
                        0x100
                    } else {
                        0
                    },
                    0,
                    0,
                ];
                79
            }
            5 => 80, // fstat; the retained graph selects its native stat copyout
            262 => {
                args[3] = u64::from(args[3] as u32);
                79
            } // newfstatat
            56 => {
                args = [args[0], args[1], args[2], args[4], args[3], 0];
                220
            } // clone TLS/child_tid order
            57 | 58 => {
                args = [
                    if entry.dispatch_number() == 57 {
                        17
                    } else {
                        0x4111
                    },
                    0,
                    0,
                    0,
                    0,
                    0,
                ];
                220
            }
            72 if !matches!(args[1] as u32, 3 | 4) => {
                // LP64 fcntl scalar commands, f_owner_ex and flock share their
                // native layout. Route through retained OFD/async/pipe controls.
                // F_GETFL/F_SETFL retain the native open-flag conversion below.
                args[1] = u64::from(args[1] as u32);
                25
            }
            158 => SessionCall::ARCH_PRCTL,
            13 => 134, // rt_sigaction
            14 => 135, // rt_sigprocmask
            15 => 139, // rt_sigreturn
            16 => 29,  // ioctl
            24 => 124, // sched_yield
            27 => 232, // mincore
            28 => 233, // madvise
            35 => 101, // nanosleep
            36 => 102, // getitimer
            37 => SessionCall::ALARM,
            38 => 103,  // setitimer
            39 => 172,  // getpid
            40 => 71,   // sendfile (LP64 off_t)
            41 => 198,  // socket
            42 => 203,  // connect
            43 => 202,  // accept
            44 => 206,  // sendto
            45 => 207,  // recvfrom
            46 => 211,  // sendmsg
            47 => 212,  // recvmsg
            48 => 210,  // shutdown
            49 => 200,  // bind
            50 => 201,  // listen
            51 => 204,  // getsockname
            52 => 205,  // getpeername
            53 => 199,  // socketpair
            54 => 208,  // setsockopt
            55 => 209,  // getsockopt
            59 => 221,  // execve
            61 => 260,  // wait4
            62 => 129,  // kill
            63 => 160,  // uname
            73 => 32,   // flock
            79 => 17,   // getcwd
            80 => 49,   // chdir
            81 => 50,   // fchdir
            91 => 52,   // fchmod
            93 => 55,   // fchown
            97 => 163,  // getrlimit
            98 => 165,  // getrusage
            99 => 179,  // sysinfo: original live Session statistics, LP64 wire layout
            101 => 117, // ptrace
            102 => 174, // getuid
            104 => 176, // getgid
            105 => 146, // setuid
            106 => 144, // setgid
            107 => 175, // geteuid
            108 => 177, // getegid
            110 => 173, // getppid
            113 => 145, // setreuid
            114 => 143, // setregid
            115 => 158, // getgroups
            116 => 159, // setgroups
            117 => 147, // setresuid
            118 => 148, // getresuid
            119 => 149, // setresgid
            120 => 150, // getresgid
            122 => 151, // setfsuid
            123 => 152, // setfsgid
            127 => 136, // rt_sigpending
            128 => 137, // rt_sigtimedwait
            129 => 138, // rt_sigqueueinfo
            130 => {
                args[5] = 0;
                133
            } // rt_sigsuspend
            131 => 132, // sigaltstack
            149 => 228, // mlock
            150 => 229, // munlock
            151 => 230, // mlockall
            152 => 231, // munlockall
            157 => 167, // prctl
            160 => 164, // setrlimit
            169 => 142, // reboot: guest-only shutdown through original Session lifecycle
            170 => 161, // sethostname
            171 => 162, // setdomainname
            186 => 178, // gettid
            200 => 130, // tkill
            202 => 98,  // futex
            203 => 122, // sched_setaffinity
            204 => 123, // sched_getaffinity
            218 => 96,  // set_tid_address
            219 => 128, // restart_syscall
            222 => 107, // timer_create
            223 => 110, // timer_settime
            224 => 108, // timer_gettime
            225 => 109, // timer_getoverrun
            226 => 111, // timer_delete
            230 => 115, // clock_nanosleep
            234 => 131, // tgkill
            247 => 95,  // waitid
            258 => 34,  // mkdirat
            260 => 54,  // fchownat
            263 => 35,  // unlinkat
            264 => 38,  // renameat
            265 => 37,  // linkat
            266 => 36,  // symlinkat
            268 => 53,  // fchmodat
            270 => {
                args[0] = u64::from(args[0] as u32);
                72 // pselect6
            }
            271 => {
                // r9 is not a ppoll argument and can contain arbitrary data.
                args[5] = 0;
                73
            }
            272 => 97,  // unshare: original namespace operations
            273 => 99,  // set_robust_list
            274 => 100, // get_robust_list
            280 => {
                args[4] = 0;
                88 // utimensat
            }
            283 => 85,  // timerfd_create
            286 => 86,  // timerfd_settime
            287 => 87,  // timerfd_gettime
            288 => 242, // accept4
            289 => 74,  // signalfd4
            290 => 19,  // eventfd2
            297 => 240, // rt_tgsigqueueinfo
            299 => 243, // recvmmsg
            302 => 261, // prlimit64
            307 => 269, // sendmmsg
            309 => 168, // getcpu
            316 => 276, // renameat2
            317 => 277, // seccomp
            319 => 279, // memfd_create
            322 => 281, // execveat
            324 => 283, // membarrier
            326 => {
                args[5] = u64::from(args[5] as u32); // unsigned int flags
                285 // copy_file_range (LP64 offsets)
            }
            332 => 291, // statx
            334 => 293, // rseq
            424 => 424, // pidfd_send_signal
            434 => 434, // pidfd_open
            435 => 435, // clone3
            436 => 436, // close_range
            438 => 438, // pidfd_getfd
            449 => 449, // futex_waitv
            452 => 452, // fchmodat2
            454 => 454, // futex_wake
            455 => 455, // futex_wait
            456 => 456, // futex_requeue
            // Native LP64 calls share the existing resource graph. Wire-specific
            // structures and pointer access are selected at compile time below.
            29 => 194,  // shmget
            30 => 196,  // shmat
            31 => 195,  // shmctl
            64 => 190,  // semget
            65 => 193,  // semop
            66 => 191,  // semctl
            67 => 197,  // shmdt
            68 => 186,  // msgget
            69 => 189,  // msgsnd
            70 => 188,  // msgrcv
            71 => 187,  // msgctl
            100 => 153, // times
            103 => 116, // syslog
            140 => 141, // getpriority
            141 => 140, // setpriority
            142 => 118, // sched_setparam
            143 => 121, // sched_getparam
            144 => 119, // sched_setscheduler
            145 => 120, // sched_getscheduler
            146 => 125, // sched_get_priority_max
            147 => 126, // sched_get_priority_min
            148 => 127, // sched_rr_get_interval
            155 => 41,  // pivot_root
            161 => 51,  // chroot
            162 => 81,  // sync
            187 => 213, // readahead
            206 => 0,   // io_setup
            207 => 1,   // io_destroy
            208 => 4,   // io_getevents
            209 => 2,   // io_submit
            210 => 3,   // io_cancel
            220 => 192, // semtimedop
            221 => 223, // fadvise64
            237 => 235, // mbind
            238 => 237, // set_mempolicy
            239 => 236, // get_mempolicy
            240 => {
                args[1] = u64::from(open_flags(args[1] as u32));
                180 // mq_open
            }
            241 => 181, // mq_unlink
            242 => 182, // mq_timedsend
            243 => 183, // mq_timedreceive
            245 => 185, // mq_getsetattr
            248 => 217, // add_key
            249 => 218, // request_key
            250 => 219, // keyctl
            251 => 30,  // ioprio_set
            252 => 31,  // ioprio_get
            277 => 84,  // sync_file_range
            295 => 69,  // preadv
            296 => 70,  // pwritev
            298 => 241, // perf_event_open
            306 => 267, // syncfs
            308 => 268, // setns
            310 => 270, // process_vm_readv
            311 => 271, // process_vm_writev
            314 => 274, // sched_setattr
            315 => 275, // sched_getattr
            321 => 280, // bpf
            323 => 282, // userfaultfd
            325 => 284, // mlock2
            327 | 328 => {
                args[5] = u64::from(args[5] as u32); // Linux rwf_t is 32-bit.
                if entry.dispatch_number() == 327 {
                    286
                } else {
                    287
                }
            }
            333 => 292, // io_pgetevents
            428 => 428, // open_tree
            429 => 429, // move_mount
            430 => 430, // fsopen
            431 => 431, // fsconfig
            432 => 432, // fsmount
            433 => 433, // fspick
            437 => 437, // openat2
            442 => 442, // mount_setattr
            444 => 444, // landlock_create_ruleset
            445 => 445, // landlock_add_rule
            446 => 446, // landlock_restrict_self
            448 => 448, // process_mrelease
            450 => 450, // set_mempolicy_home_node
            457 => 457, // statmount
            458 => 458, // listmount
            _ => match decode(entry) {
                Decoded::Shared(call) => {
                    return SessionCall {
                        number: call.number as u32,
                        args: call.args,
                    };
                }
                Decoded::Mapping(number, args) | Decoded::Clock(number, args) => {
                    return SessionCall { number, args };
                }
                _ => SessionCall::WIRE,
            },
        };
        SessionCall { number, args }
    }
    #[inline]
    fn dispatch_session(
        linux: &mut Linux,
        task: u32,
        entry: SyscallEntry<Self>,
        memory: &mut Memory,
        io: &mut impl crate::execution_io::Output,
    ) -> SyscallReturn {
        let call = Self::session_call(entry);
        if matches!(call.number, SessionCall::WIRE | SessionCall::ARCH_PRCTL) {
            return Self::dispatch(linux, task, entry, memory, io, false);
        }
        // Mapping permissions/windows and the x86-only MAP_32BIT flag still
        // belong to the native mapping ABI, after Session's original-mm admission.
        if matches!(
            decode(entry),
            Decoded::Mapping(..) | Decoded::StatAt(..) | Decoded::Fstat(..)
        ) {
            return Self::dispatch(linux, task, entry, memory, io, false);
        }
        linux.dispatch_shared_entry(
            task,
            entry,
            SharedCall {
                number: u64::from(call.number),
                args: call.args,
            },
            memory,
            io,
            false,
        )
    }
}
