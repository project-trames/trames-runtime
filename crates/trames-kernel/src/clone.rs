// SPDX-License-Identifier: GPL-3.0-or-later
//! Import task-creation arguments before the original birth transaction.
//! This module owns no PID table, task slot, VM, files or scheduling authority.
use core::marker::PhantomData;
use trames_execution::{Aarch64Abi, CloneRegisters, GuestAbi, SyscallEntry, X86_64Abi};
use trames_memory::{CpuMemory, UserAbi};
use trames_vfs::Errno;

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
impl CloneArguments {
    /// Existing session birth transaction's internal argument order. This is
    /// not a guest syscall identity and must not be used for seccomp/ptrace.
    #[inline]
    pub fn birth_arguments(self) -> [u64; 6] {
        [
            self.flags,
            self.stack,
            self.parent_tid,
            self.tls,
            self.child_tid,
            0,
        ]
    }
}

/// Sealed through UserAbi/GuestAbi; both implementations are host independent.
pub trait CloneAbi: UserAbi {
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
            58 => Some(0x4100 | 17),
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
impl<A: CloneAbi> CloneFor<A> {
    /// Unknown syscall numbers return None; policy must use the original entry.
    pub fn import(
        entry: SyscallEntry<A>,
        memory: &mut impl CpuMemory,
    ) -> Option<Result<Self, Errno>> {
        let number = entry.dispatch_number();
        if number == 435 {
            return Some(A::with_user(memory, |memory| {
                Self::clone3(entry.args[0], entry.args[1], memory)
            }));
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
        // Legacy clone aliases pidfd and parent_tid; clone3 has separate fields.
        if arguments.flags & CLONE_PIDFD != 0 && arguments.flags & (0x100000 | 0x400000) != 0 {
            return Some(Err(Errno(22)));
        }
        Some(Ok(Self {
            pidfd_address: arguments.parent_tid,
            arguments,
            cgroup: None,
            abi: PhantomData,
        }))
    }
    fn clone3(address: u64, size: u64, memory: &mut impl CpuMemory) -> Result<Self, Errno> {
        if size < 64 {
            return Err(Errno(22));
        }
        if size > trames_memory::PAGE_SIZE {
            return Err(Errno(7));
        }
        let mut bytes = vec![0; size as usize];
        memory.read(address, &mut bytes).map_err(|_| Errno(14))?;
        if bytes
            .get(88..)
            .is_some_and(|tail| tail.iter().any(|b| *b != 0))
        {
            return Err(Errno(7));
        }
        let word = |offset: usize| {
            let mut value = [0; 8];
            let start = offset.min(bytes.len());
            let count = bytes.len().saturating_sub(offset).min(8);
            value[..count].copy_from_slice(&bytes[start..start + count]);
            u64::from_le_bytes(value)
        };
        let flags = word(0);
        let signal = word(32);
        if flags & (0xff | 0x0040_0000) != 0
            || flags & (1 << 32) != 0 && flags & 0x800 != 0
            || flags & (0x8000 | 0x10000) != 0 && signal != 0
            || signal > 64
            || word(64) != 0
            || word(72) != 0
            || flags & CLONE_INTO_CGROUP != 0 && (bytes.len() < 88 || word(80) > i32::MAX as u64)
        {
            return Err(Errno(22));
        }
        let stack = word(40);
        let size = word(48);
        if (stack == 0) != (size == 0) {
            return Err(Errno(22));
        }
        let top = stack
            .checked_add(size)
            .filter(|top| *top <= A::ADDRESS_LIMIT)
            .ok_or(Errno(22))?;
        if flags & CLONE_PIDFD != 0 && flags & 0x100000 != 0 && word(8) == word(24) {
            return Err(Errno(22));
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
    pub fn child_start(&self) -> Result<ChildStartFor<A>, Errno> {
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
    pub fn new(stack: u64, tls: Option<u64>) -> Result<Self, Errno> {
        if tls.is_some_and(|tls| !A::valid_tls(tls)) {
            return Err(Errno(1));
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

#[cfg(test)]
mod tests;
