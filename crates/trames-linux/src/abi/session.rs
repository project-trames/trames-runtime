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
            72 if matches!(args[1] as u32, 5..=7 | 36..=38) => {
                // Native LP64 flock has the original 32-byte layout. Keep
                // blocking commands on Session's retained record-lock path.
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
            130 => 133, // rt_sigsuspend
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
            270 => 72,  // pselect6
            271 => {
                // r9 is not a ppoll argument and can contain arbitrary data.
                args[5] = 0;
                73
            }
            272 => 97,  // unshare: original namespace operations
            273 => 99,  // set_robust_list
            274 => 100, // get_robust_list
            280 => 88,  // utimensat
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
            326 => 285, // copy_file_range (LP64 offsets)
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
