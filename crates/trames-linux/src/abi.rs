// SPDX-License-Identifier: GPL-3.0-or-later
//! Guest wire ABI at the solo syscall boundary. Shared handler numbers below
//! are internal legacy ARM IDs, never guest-visible syscall identities.
use crate::{Aarch64Abi, Linux, SyscallAbi, SyscallEntry, SyscallReturn, X86_64Abi};
use trames_memory::{Access, CpuMemory, Memory, UserAbi, UserMemoryAccess};
use trames_vfs::{Errno, AT_FDCWD};
mod session;
pub use session::{SessionCall, SessionSyscallAbi};

/// Compile-time syscall frontend. Implementations are restricted to the sealed
/// architecture types; the shared dispatcher is monomorphized for its caller.
pub trait LinuxSyscallAbi: SyscallAbi + crate::LinuxMemoryAbi {
    #[doc(hidden)]
    fn dispatch(
        linux: &mut Linux,
        task: u32,
        entry: SyscallEntry<Self>,
        memory: &mut Memory,
        io: &mut impl crate::execution_io::Output,
        trace: bool,
    ) -> SyscallReturn;
    #[doc(hidden)]
    fn unsupported(linux: &Linux, entry: SyscallEntry<Self>, errno: u32);
}
impl LinuxSyscallAbi for Aarch64Abi {
    #[inline(always)]
    fn dispatch(
        linux: &mut Linux,
        task: u32,
        entry: SyscallEntry<Self>,
        memory: &mut Memory,
        io: &mut impl crate::execution_io::Output,
        trace: bool,
    ) -> SyscallReturn {
        // No architecture branch, mapping table, decoded enum, or extra errno
        // validation on the original ARM path.
        linux.dispatch_shared_entry(
            task,
            entry,
            SharedCall {
                number: entry.dispatch_number() as u64,
                args: entry.args,
            },
            memory,
            io,
            trace,
        )
    }
    fn unsupported(linux: &Linux, entry: SyscallEntry<Self>, errno: u32) {
        linux.vfs.log_syscall(
            entry.dispatch_number() as u64,
            entry.instruction_pc,
            entry.args,
            errno,
            &linux.command_name.get(),
        );
    }
}
impl LinuxSyscallAbi for X86_64Abi {
    #[inline]
    fn dispatch(
        linux: &mut Linux,
        task: u32,
        entry: SyscallEntry<Self>,
        memory: &mut Memory,
        io: &mut impl crate::execution_io::Output,
        trace: bool,
    ) -> SyscallReturn {
        match decode(entry) {
            Decoded::Shared(call) => {
                linux.dispatch_shared_entry(task, entry, call, memory, io, trace)
            }
            decoded => {
                let result = Self::with_owner(memory, |memory| decoded.invoke(linux, memory, io));
                linux.finish_entry(entry, result, trace)
            }
        }
    }
    fn unsupported(linux: &Linux, entry: SyscallEntry<Self>, errno: u32) {
        // The existing VFS name table is ARM-specific. Retain the x86 identity.
        linux.vfs.kernel_log_capability().diagnostic(
            4,
            &format!(
                "abi=x86_64 arch={:#x} syscall={} pc={:#x} args={:x?} unsupported errno={errno}",
                Self::AUDIT_ARCH,
                entry.number,
                entry.instruction_pc,
                entry.args,
            ),
        );
    }
}
pub(crate) struct SharedCall {
    pub number: u64,
    pub args: [u64; 6],
}
enum Decoded {
    Shared(SharedCall),
    StatAt([u64; 6]),
    Fstat([u64; 6]),
    Fcntl([u64; 6]),
    Dup2([u64; 6]),
    Clock(u32, [u64; 6]),
    Mapping(u32, [u64; 6]),
    Time(u64),
    #[cfg(feature = "guest-amd64")]
    Invalid,
    Unsupported,
}
impl Decoded {
    fn invoke(
        self,
        linux: &mut Linux,
        memory: &mut <X86_64Abi as UserAbi>::Owner<'_>,
        io: &mut impl crate::execution_io::Output,
    ) -> Result<u64, Errno> {
        match self {
            Self::StatAt(a) => {
                // Resolve once, then serialize the original metadata. Do not
                // use a temporary guest buffer or run an ARM copyout first.
                if a[3] as u32 & !0x1900 != 0 {
                    return Err(Errno(22));
                }
                let path = if a[1] == 0 && a[3] & 0x1000 != 0 {
                    Vec::new()
                } else {
                    Linux::path(memory, a[1])?
                };
                let stat = if path.is_empty() && a[3] & 0x1000 != 0 {
                    if a[0] as i32 == AT_FDCWD {
                        linux.vfs.stat_at(AT_FDCWD, b".")?
                    } else {
                        linux.vfs.stat_fd(a[0] as u32)?
                    }
                } else {
                    linux
                        .vfs
                        .stat_at_flags(a[0] as i32, &path, a[3] & 0x100 != 0)?
                };
                memory
                    .write(a[2], &x86_stat(&stat))
                    .map_err(|_| Errno(14))?;
                Ok(0)
            }
            Self::Fstat(a) => {
                let stat = linux.vfs.stat_fd(a[0] as u32)?;
                Linux::check(memory, a[1], 144, Access::Write)?;
                memory
                    .write(a[1], &x86_stat(&stat))
                    .map_err(|_| Errno(14))?;
                Ok(0)
            }
            Self::Fcntl(mut a) => {
                a[1] = a[1] as u32 as u64;
                // Other command families need their own layout/error-order
                // validation before being exposed through the amd64 frontend.
                if !matches!(a[1], 0..=7 | 36..=38 | 1030 | 1033 | 1034) {
                    return Err(Errno(38));
                }
                if a[1] == 4 {
                    a[2] = open_flags(a[2] as u32) as u64;
                }
                let result = linux.syscall_for::<X86_64Abi>(25, a, memory, io)?;
                Ok(if a[1] == 3 {
                    open_flags(result as u32) as u64
                } else {
                    result
                })
            }
            Self::Dup2(a) => {
                let old = a[0] as u32;
                let new = a[1] as u32;
                if old == new {
                    linux.vfs.flags(old)?;
                    Ok(new as u64)
                } else {
                    linux.vfs.dup3(old, new, 0).map(u64::from)
                }
            }
            Self::Clock(number, a) => crate::clock_read(
                memory,
                number,
                a[0],
                a[1],
                linux.uring_clock,
                Some(linux.boot_clock),
                None,
            ),
            Self::Mapping(number, a) => {
                linux.mapping_syscall::<X86_64Abi>(number, a, memory.owner_mut())
            }
            Self::Time(address) => {
                let seconds = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_err(|_| Errno(5))?
                    .as_secs();
                if address != 0 {
                    memory
                        .write(address, &seconds.to_le_bytes())
                        .map_err(|_| Errno(14))?;
                }
                Ok(seconds)
            }
            #[cfg(feature = "guest-amd64")]
            Self::Invalid => Err(Errno(22)),
            Self::Unsupported => Err(Errno(38)),
            Self::Shared(call) => {
                linux.syscall_for::<X86_64Abi>(call.number, call.args, memory, io)
            }
        }
    }
}

fn decode(entry: SyscallEntry<X86_64Abi>) -> Decoded {
    let mut a = entry.args;
    let number = entry.dispatch_number();
    // Explicit LP64 allowlist. In particular x32's bit 30, negative numbers,
    // and unadapted calls must never fall through to a same-numbered ARM call.
    let handler = match number {
        0 => 63, // read
        1 => 64, // write
        2 | 85 => {
            // open / creat -> openat
            let (flags, mode) = if number == 85 {
                (0x241, a[1])
            } else {
                (a[1], a[2])
            };
            a = [
                AT_FDCWD as i64 as u64,
                a[0],
                open_flags(flags as u32) as u64,
                mode,
                0,
                0,
            ];
            56
        }
        3 => 57,
        4 | 6 => {
            return Decoded::StatAt([
                AT_FDCWD as i64 as u64,
                a[0],
                a[1],
                if number == 6 { 0x100 } else { 0 },
                0,
                0,
            ])
        }
        5 => return Decoded::Fstat(a),
        8 => 62,
        9 => return Decoded::Mapping(222, a),
        10 => return Decoded::Mapping(226, a),
        11 => return Decoded::Mapping(215, a),
        12 => return Decoded::Mapping(214, a),
        25 => return Decoded::Mapping(216, a),
        26 => {
            // msync retains the original asynchronous writeback path. Linux's
            // flags argument is an int; raw policy identity stays in entry.
            a[2] = u64::from(a[2] as u32);
            227
        }
        27 => 232, // mincore
        28 => 233, // madvise
        17 => 67,
        18 => 68,
        19 => 65,
        20 => 66,
        21 => {
            a = [AT_FDCWD as i64 as u64, a[0], a[1] as u32 as u64, 0, 0, 0];
            48
        }
        22 => {
            a = [a[0], 0, 0, 0, 0, 0];
            59
        }
        32 => 23,
        33 => return Decoded::Dup2(a),
        60 => 93,
        72 => return Decoded::Fcntl(a),
        74 => 82,
        75 => 83,
        76 => 45,
        77 => 46,
        89 => {
            a = [AT_FDCWD as i64 as u64, a[0], a[1], a[2], 0, 0];
            78
        }
        95 => 166,
        96 => 169,
        125 => 90, // capget: common versioned u32 header/data records
        126 => 91, // capset: original credential ownership and permission checks
        133 => {
            a = [
                AT_FDCWD as i64 as u64,
                a[0],
                a[1] as u32 as u64,
                a[2] as u32 as u64,
                0,
                0,
            ];
            33 // mknod -> original namespace operation
        }
        135 => 92, // personality: original per-task word, no ISA mode switching
        165 => 40, // mount: retained guest VFS namespace operation
        166 => {
            a[1] = u64::from(a[1] as u32); // umount2 flags are int
            39
        }
        // Linux LP64 statfs is the same 120-byte wire record on both ISAs.
        137 => 43,
        138 => 44,
        170 => 161, // sethostname: shared UTS ownership and int length
        171 => 162, // setdomainname
        188..=190 => {
            // set/lset/fsetxattr: pointers and size_t stay LP64, flags are int.
            a[4] = u64::from(a[4] as u32);
            u64::from(number - 183)
        }
        // get/list/remove, including no-follow and descriptor variants. The
        // original namespace importer owns path lookup and byte copyout.
        191..=199 => u64::from(number - 183),
        201 => return Decoded::Time(a[0]),
        #[cfg(feature = "guest-amd64")]
        213 => {
            if a[0] as i32 <= 0 {
                return Decoded::Invalid;
            }
            a = [0; 6];
            20
        }
        #[cfg(feature = "guest-amd64")]
        232 => {
            // epoll_wait has four arguments; r8/r9 are arbitrary guest state.
            a[4] = 0;
            a[5] = 0;
            22
        }
        #[cfg(feature = "guest-amd64")]
        233 => 21,
        #[cfg(feature = "guest-amd64")]
        281 => 22,
        #[cfg(feature = "guest-amd64")]
        291 => 20,
        #[cfg(feature = "guest-amd64")]
        441 => 441,
        228 => return Decoded::Clock(113, a),
        229 => return Decoded::Clock(114, a),
        217 => 61,
        231 => 94,
        253 => {
            a = [0; 6]; // inotify_init has no flags argument
            26
        }
        254 => 27, // inotify_add_watch
        255 => 28, // inotify_rm_watch
        294 => 26, // inotify_init1: same NONBLOCK/CLOEXEC bits
        257 => {
            a[2] = open_flags(a[2] as u32) as u64;
            56
        }
        259 => {
            a[2] = u64::from(a[2] as u32);
            a[3] = u64::from(a[3] as u32);
            33 // mknodat
        }
        262 => return Decoded::StatAt(a),
        267 => 78,
        269 => {
            a[2] = a[2] as u32 as u64;
            48
        }
        275 => {
            a[5] = u64::from(a[5] as u32); // splice flags, LP64 offset pointers
            76
        }
        276 => {
            a[3] = u64::from(a[3] as u32); // tee flags, LP64 byte count
            77
        }
        285 => {
            a[1] = u64::from(a[1] as u32); // fallocate mode is int; offsets stay LP64
            47
        }
        292 => 24,
        293 => {
            a[1] = open_flags(a[1] as u32) as u64;
            59
        }
        318 => 278,
        #[cfg(feature = "guest-amd64")]
        425..=427 => u64::from(number),
        439 => {
            a[2] = a[2] as u32 as u64;
            a[3] = a[3] as u32 as u64;
            439
        }
        _ => return Decoded::Unsupported,
    };
    Decoded::Shared(SharedCall {
        number: handler,
        args: a,
    })
}

/// Bits 14/15 and 16/17 trade places between x86 and the current VFS format.
/// All other bits, including unknown ones, retain their original meaning so
/// existing open/fcntl validation and ignore rules run in the original order.
/// The permutation is its own inverse (including O_TMPFILE's directory bit).
pub(crate) fn open_flags(flags: u32) -> u32 {
    (flags & !0x3c000) | ((flags & 0xc000) << 2) | ((flags & 0x30000) >> 2)
}

/// VFS currently exports the 128-byte ARM stat record. Serialize fields into
/// Linux x86-64's 144-byte layout; never reinterpret a host libc structure.
pub(crate) fn x86_stat(source: &[u8; 128]) -> [u8; 144] {
    let mut bytes = [0; 144];
    bytes[..16].copy_from_slice(&source[..16]);
    let links = u32::from_le_bytes(source[20..24].try_into().unwrap());
    bytes[16..24].copy_from_slice(&(links as u64).to_le_bytes());
    bytes[24..28].copy_from_slice(&source[16..20]);
    bytes[28..36].copy_from_slice(&source[24..32]);
    bytes[40..48].copy_from_slice(&source[32..40]);
    bytes[48..56].copy_from_slice(&source[48..56]);
    let block_size = i32::from_le_bytes(source[56..60].try_into().unwrap());
    bytes[56..64].copy_from_slice(&(block_size as i64).to_le_bytes());
    bytes[64..120].copy_from_slice(&source[64..120]);
    bytes
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod memory_tests;

#[cfg(test)]
mod pointer_tests;

#[cfg(all(test, feature = "guest-amd64"))]
mod shared_tests;
