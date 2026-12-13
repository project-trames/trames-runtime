// SPDX-License-Identifier: GPL-3.0-or-later
//! Import task-creation arguments before the original birth transaction.
//! This module owns no PID table, task slot, VM, files or scheduling authority.
use crate::credentials::namespace::transition::{SIGHAND, THREAD, VM};
use core::marker::PhantomData;
use trames_execution::{Aarch64Abi, CloneRegisters, GuestAbi, SyscallEntry, X86_64Abi};
mod admission;
pub use admission::BirthPlan;
#[cfg(feature = "hosted")]
use trames_memory::{CpuMemory, UserAbi};
#[cfg(feature = "hosted")]
use trames_vfs::Errno;

const VFORK: u64 = 0x4000;
const PARENT: u64 = 0x8000;
const PARENT_SETTID: u64 = 0x100000;
const DETACHED: u64 = 0x400000;
const CLEAR_SIGHAND: u64 = 1 << 32;
const MAX_ARGS: u64 = 4096;
#[cfg(feature = "hosted")]
const _: () = assert!(MAX_ARGS == trames_memory::PAGE_SIZE);
pub const CLONE_PIDFD: u64 = 0x1000;
pub const CLONE_SETTLS: u64 = 0x80000;
pub const CLONE_INTO_CGROUP: u64 = 1 << 33;

/// Named Linux arguments; no architecture discriminator is stored here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CloneArguments {
    pub flags: u64,
    pub stack: u64,
    pub parent_tid: u64,
    pub child_tid: u64,
    pub tls: u64,
}

/// Sealed through GuestAbi. Neither implementation depends on the host.
pub trait CloneAbi: GuestAbi {
    const CLONE_NUMBER: u32;
    fn legacy_arguments(args: [u64; 6]) -> CloneArguments;
    fn simple_flags(number: u32) -> Option<u64>;
    fn valid_tls(tls: u64) -> bool;
}
impl CloneAbi for Aarch64Abi {
    const CLONE_NUMBER: u32 = 220;
    #[inline]
    fn legacy_arguments(a: [u64; 6]) -> CloneArguments {
        CloneArguments {
            flags: a[0] as u32 as u64,
            stack: a[1],
            parent_tid: a[2],
            tls: a[3],
            child_tid: a[4],
        }
    }
    #[inline]
    fn simple_flags(_: u32) -> Option<u64> {
        None
    }
    #[inline]
    fn valid_tls(_: u64) -> bool {
        true
    }
}
impl CloneAbi for X86_64Abi {
    const CLONE_NUMBER: u32 = 56;
    #[inline]
    fn legacy_arguments(a: [u64; 6]) -> CloneArguments {
        CloneArguments {
            flags: a[0] as u32 as u64,
            stack: a[1],
            parent_tid: a[2],
            child_tid: a[3],
            tls: a[4],
        }
    }
    #[inline]
    fn simple_flags(number: u32) -> Option<u64> {
        match number {
            57 => Some(17),
            58 => Some(VFORK | VM | 17),
            _ => None,
        }
    }
    #[inline]
    fn valid_tls(tls: u64) -> bool {
        tls < Self::ADDRESS_LIMIT
    }
}

/// Owned imported input, ready for the existing namespace/resource admission.
/// Import has no birth side effects. Unsupported set_tid arrays retain the
/// session's EINVAL behavior; this is not a new full clone3 implementation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CloneFor<A: CloneAbi> {
    pub arguments: CloneArguments,
    pub pidfd_address: u64,
    pub cgroup: Option<u32>,
    abi: PhantomData<A>,
}
#[cfg(feature = "hosted")]
impl<A: CloneAbi + UserAbi> CloneFor<A> {
    pub fn import(
        entry: SyscallEntry<A>,
        memory: &mut impl CpuMemory,
    ) -> Option<Result<Self, Errno>> {
        Self::decode(entry, |address, bytes| {
            A::with_user(memory, |user| user.read(address, bytes).map_err(|_| 14u32))
        })
        .map(|result| result.map_err(Errno))
    }
}

impl<A: CloneAbi> CloneFor<A> {
    /// Policy sees the original entry. The deployment supplies one ABI-aware
    /// user copy for clone3, and no copy for legacy calls or invalid lengths.
    pub fn decode(
        entry: SyscallEntry<A>,
        read: impl FnOnce(u64, &mut [u8]) -> Result<(), u32>,
    ) -> Option<Result<Self, u32>> {
        let number = entry.dispatch_number();
        if number == 435 {
            return Some(Self::clone3(entry.args[0], entry.args[1], read));
        }
        let arguments = if number == A::CLONE_NUMBER {
            A::legacy_arguments(entry.args)
        } else {
            CloneArguments {
                flags: A::simple_flags(number)?,
                stack: 0,
                parent_tid: 0,
                child_tid: 0,
                tls: 0,
            }
        };
        Some(Self::legacy(arguments))
    }

    pub fn legacy(arguments: CloneArguments) -> Result<Self, u32> {
        // Legacy clone aliases pidfd and parent_tid. clone3 has separate fields.
        if arguments.flags & CLONE_PIDFD != 0 && arguments.flags & (PARENT_SETTID | DETACHED) != 0 {
            return Err(22);
        }
        Ok(Self {
            pidfd_address: arguments.parent_tid,
            arguments,
            cgroup: None,
            abi: PhantomData,
        })
    }

    fn clone3(
        address: u64,
        size: u64,
        read: impl FnOnce(u64, &mut [u8]) -> Result<(), u32>,
    ) -> Result<Self, u32> {
        if size < 64 {
            return Err(22);
        }
        if size > MAX_ARGS {
            return Err(7);
        }
        // v0..v2 fit in a small, zero-extended stack snapshot. Only a future
        // extension needs scratch space, bounded by a guest page.
        let mut header = [0u8; 88];
        let len = size as usize;
        if len <= header.len() {
            read(address, &mut header[..len])?;
        } else {
            let mut bytes = alloc::vec![0;len];
            read(address, &mut bytes)?;
            let (known, tail) = bytes.split_at(header.len());
            if tail.iter().any(|b| *b != 0) {
                return Err(7);
            }
            header.copy_from_slice(known);
        }
        let word =
            |offset: usize| u64::from_le_bytes(header[offset..offset + 8].try_into().unwrap());
        let flags = word(0);
        let signal = word(32);
        if flags & (0xff | DETACHED) != 0
            || flags & CLEAR_SIGHAND != 0 && flags & SIGHAND != 0
            || flags & (PARENT | THREAD) != 0 && signal != 0
            || signal > 64
            || word(64) != 0
            || word(72) != 0
            || flags & CLONE_INTO_CGROUP != 0 && (len < 88 || word(80) > i32::MAX as u64)
        {
            return Err(22);
        }
        let stack = word(40);
        let size = word(48);
        if (stack == 0) != (size == 0) {
            return Err(22);
        }
        let top = stack
            .checked_add(size)
            .filter(|top| *top <= A::ADDRESS_LIMIT)
            .ok_or(22u32)?;
        if flags & CLONE_PIDFD != 0 && flags & PARENT_SETTID != 0 && word(8) == word(24) {
            return Err(22);
        }
        Ok(Self {
            arguments: CloneArguments {
                flags: (flags & !CLONE_INTO_CGROUP) | signal,
                stack: top,
                parent_tid: word(24),
                child_tid: word(16),
                tls: word(56),
            },
            pidfd_address: word(8),
            cgroup: (flags & CLONE_INTO_CGROUP != 0).then(|| word(80) as u32),
            abi: PhantomData,
        })
    }
    pub fn child_start(&self) -> Result<ChildStartFor<A>, u32> {
        ChildStartFor::new(
            self.arguments.stack,
            (self.arguments.flags & CLONE_SETTLS != 0).then_some(self.arguments.tls),
        )
    }
}

/// A validated cold-boundary edit of an already inherited context. In
/// particular a zero legacy stack inherits RSP/SP, and absent SETTLS inherits
/// the parent's complete TLS context. No user-memory access is needed here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChildStartFor<A: CloneAbi> {
    stack: u64,
    tls: Option<u64>,
    abi: PhantomData<A>,
}
impl<A: CloneAbi> ChildStartFor<A> {
    pub fn new(stack: u64, tls: Option<u64>) -> Result<Self, u32> {
        if tls.is_some_and(|tls| !A::valid_tls(tls)) {
            return Err(1);
        }
        Ok(Self {
            stack,
            tls,
            abi: PhantomData,
        })
    }
    /// The ABI must match the state; an amd64 start cannot edit ARM registers.
    /// ```compile_fail
    /// use trames_execution::{Aarch64State, X86_64Abi};
    /// let start = trames_kernel::clone::ChildStartFor::<X86_64Abi>::new(0, None).unwrap();
    /// start.apply(&mut Aarch64State::default());
    /// ```
    #[inline]
    pub fn apply(&self, child: &mut impl CloneRegisters<Abi = A>) {
        child.child_return_zero();
        if self.stack != 0 {
            child.set_child_stack(self.stack);
        }
        if let Some(tls) = self.tls {
            child.set_child_tls(tls);
        }
    }
}

#[cfg(all(test, feature = "hosted"))]
mod tests;
