// SPDX-License-Identifier: GPL-3.0-or-later
//! Compile-time mapping ABI. Resource ownership and publication remain shared.
use crate::Linux;
use trames_execution::{Aarch64Abi, GuestAbi, X86_64Abi};
use trames_memory::{Memory, Permissions, PAGE_SIZE};
use trames_vfs::Errno;

pub trait LinuxMemoryAbi: GuestAbi + trames_memory::UserAbi {
    const MMAP_FLAGS_EXTRA: u64;
    fn mapping_address(address: u64) -> u64;
    fn permissions(prot: u64) -> Permissions;
    fn report_no_read(prot: u64) -> bool;
    fn mmap_window(flags: u64) -> (u64, u64);
    #[inline(always)]
    fn hint_address(address: u64, _: u64) -> Option<u64> {
        Some(address & !(PAGE_SIZE - 1))
    }
    #[inline(always)]
    fn hint_available(memory: &Memory, address: u64, len: u64, flags: u64) -> bool {
        let (_, high) = Self::mmap_window(flags);
        let high = high.min(memory.va_limit());
        address.checked_add(len).is_some_and(|end| end <= high) && memory.is_free(address, len)
    }
    #[inline(always)]
    fn mapping_fits(address: u64, len: u64) -> bool {
        address < Self::ADDRESS_LIMIT
            && address
                .checked_add(len)
                .is_some_and(|end| end <= Self::ADDRESS_LIMIT)
    }
    fn find_mapping(memory: &Memory, start: u64, len: u64, flags: u64) -> Option<u64> {
        let (low, high) = Self::mmap_window(flags);
        let high = high.min(memory.va_limit());
        let start = if start >= high {
            low.max(0x1000_0000)
        } else {
            start.max(low)
        };
        let fits = |at: u64| at.checked_add(len).is_some_and(|end| end <= high);
        let first = memory.find_free(start, len).filter(|&at| fits(at));
        // The 256 MiB placement hint is not the ABI floor. On exhaustion
        // include low holes beside a static executable's brk, without
        // crossing MAP_32BIT's lower bound or returning a null pointer.
        let fallback = low.max(PAGE_SIZE);
        first.or_else(|| {
            (start > fallback)
                .then(|| memory.find_free(fallback, len).filter(|&at| fits(at)))
                .flatten()
        })
    }
}
impl LinuxMemoryAbi for Aarch64Abi {
    const MMAP_FLAGS_EXTRA: u64 = 0;
    #[inline(always)]
    fn mapping_address(address: u64) -> u64 {
        crate::memory_queries::untag_mapping(address)
    }
    #[inline(always)]
    fn permissions(prot: u64) -> Permissions {
        Permissions {
            read: prot & 3 != 0,
            write: prot & 2 != 0,
            execute: prot & 4 != 0,
        }
    }
    #[inline(always)]
    fn report_no_read(prot: u64) -> bool {
        prot & 3 == 2
    }
    #[inline(always)]
    fn mmap_window(_: u64) -> (u64, u64) {
        (0, Self::ADDRESS_LIMIT)
    }
    // ARM keeps its original Memory range/error validation and hint path.
    #[inline(always)]
    fn mapping_fits(_: u64, _: u64) -> bool {
        true
    }
    #[inline(always)]
    fn hint_available(memory: &Memory, address: u64, len: u64, _: u64) -> bool {
        address
            .checked_add(len)
            .is_some_and(|end| end <= memory.va_limit())
            && memory.is_free(address, len)
    }
    // Retain the legacy ARM cursor policy for the full address space. A small
    // JIT layout must recycle holes once its upward cursor reaches the end.
    fn find_mapping(memory: &Memory, start: u64, len: u64, _: u64) -> Option<u64> {
        // Keep legacy placement unchanged unless the caller opted into a
        // smaller JIT address space. Its reservation cursor lives in the upper
        // half of that space, rather than at the legacy 64TiB hint.
        let start =
            if memory.va_limit() < trames_memory::ADDRESS_LIMIT && start >= memory.va_limit() {
                memory.va_limit() / 2
            } else {
                start
            };
        memory.find_free(start, len).or_else(|| {
            (memory.va_limit() < trames_memory::ADDRESS_LIMIT && start != 0x1000_0000)
                .then(|| memory.find_free(0x1000_0000, len))
                .flatten()
        })
    }
}
impl LinuxMemoryAbi for X86_64Abi {
    #[inline(always)]
    fn hint_address(address: u64, flags: u64) -> Option<u64> {
        if flags & 0x40 != 0 {
            address
                .checked_add(PAGE_SIZE - 1)
                .map(|at| at & !(PAGE_SIZE - 1))
        } else {
            Some(address & !(PAGE_SIZE - 1))
        }
    }
    const MMAP_FLAGS_EXTRA: u64 = 0x40; // MAP_32BIT
    #[inline(always)]
    fn mapping_address(address: u64) -> u64 {
        address
    }
    #[inline(always)]
    fn permissions(prot: u64) -> Permissions {
        // Baseline x86 paging has no execute-only or write-only permission.
        // Pkeys/READ_IMPLIES_EXEC are not enabled by the current task profile.
        Permissions {
            read: prot & 7 != 0,
            write: prot & 2 != 0,
            execute: prot & 4 != 0,
        }
    }
    #[inline(always)]
    fn report_no_read(prot: u64) -> bool {
        prot & 1 == 0 && prot & 6 != 0
    }
    #[inline(always)]
    fn mmap_window(flags: u64) -> (u64, u64) {
        if flags & 0x40 != 0 && flags & (0x10 | 0x100000) == 0 {
            (1 << 30, 1 << 31)
        } else {
            (0, Self::ADDRESS_LIMIT)
        }
    }
}
impl Linux {
    pub(crate) fn mapping_syscall<A: LinuxMemoryAbi>(
        &mut self,
        number: u32,
        a: [u64; 6],
        memory: &mut Memory,
    ) -> Result<u64, Errno> {
        match number {
            214 => Ok(self.brk_for::<A>(a[0], memory)),
            222 => self.mmap_impl_for::<A>(a, memory, false),
            216 => self.mremap_for::<A>(a, memory),
            215 | 226 => self.mapping_control::<A>(number, a, memory),
            _ => unreachable!("statically decoded mapping call"),
        }
    }
    #[inline(always)]
    pub(crate) fn mapping_control<A: LinuxMemoryAbi>(
        &self,
        number: u32,
        a: [u64; 6],
        memory: &mut Memory,
    ) -> Result<u64, Errno> {
        let Some((start, len, edit)) = Self::anonymous_edit_args::<A>(number, a)? else {
            return Ok(0);
        };
        match edit {
            trames_memory::parallel::AnonymousEdit::Unmap => memory.unmap(start, len),
            trames_memory::parallel::AnonymousEdit::Protect(permissions) => {
                memory.protect(start, len, permissions)
            }
            trames_memory::parallel::AnonymousEdit::Discard => memory.discard(start, len),
        }
        .map_err(Self::memory_errno)?;
        if number == 226 {
            memory.report_write_only(start, len, A::report_no_read(a[2]));
        }
        Ok(0)
    }

    /// Same ABI preflight for joined and concurrent original-mm edits.
    fn anonymous_edit_args<A: LinuxMemoryAbi>(
        number: u32,
        a: [u64; 6],
    ) -> Result<Option<(u64, u64, trames_memory::parallel::AnonymousEdit)>, Errno> {
        use trames_memory::parallel::AnonymousEdit;
        let start = A::mapping_address(a[0]);
        if number == 226 && a[2] & !7 != 0 {
            return Err(Errno(22));
        }
        if number == 233 && !start.is_multiple_of(PAGE_SIZE) {
            return Err(Errno(22));
        }
        if number != 215 && a[1] == 0 {
            return if start.is_multiple_of(PAGE_SIZE) {
                Ok(None)
            } else {
                Err(Errno(22))
            };
        }
        let len = Self::page_length(a[1])
            .map_err(|error| if number == 226 { Errno(12) } else { error })?;
        if !start.is_multiple_of(PAGE_SIZE) {
            return Err(Errno(22));
        }
        if !A::mapping_fits(start, len) {
            return Err(Errno(if number == 215 { 22 } else { 12 }));
        }
        let edit = match number {
            215 => AnonymousEdit::Unmap,
            226 => AnonymousEdit::Protect(A::permissions(a[2])),
            233 => AnonymousEdit::Discard,
            _ => unreachable!("original anonymous mapping call"),
        };
        Ok(Some((start, len, edit)))
    }

    pub fn mapping_live_for<A: LinuxMemoryAbi>(
        &mut self,
        number: u32,
        a: [u64; 6],
        memory: &mut Memory,
    ) -> Option<Result<u64, Errno>> {
        if !matches!(number, 215 | 226) && !(number == 233 && a[2] as u32 == 4) {
            return None;
        }
        let parsed = match Self::anonymous_edit_args::<A>(number, a) {
            Ok(Some(parsed)) => parsed,
            Ok(None) => return Some(Ok(0)),
            Err(error) => return Some(Err(error)),
        };
        let (start, len, edit) = parsed;
        let result = memory.edit_anonymous_live(start, len, edit)?;
        if result.is_ok() && number == 226 {
            memory.report_write_only(start, len, A::report_no_read(a[2]));
        }
        Some(result.map(|()| 0).map_err(Self::memory_errno))
    }
}

#[test]
fn amd64_mmap_falls_back_below_the_normal_cursor_without_escaping_map32() {
    let mut memory = Memory::default();
    memory.set_va_limit(1 << 32).unwrap();
    memory.map(0x8800_0000, PAGE_SIZE, Permissions::RW).unwrap();
    memory.map(0x0040_0000, PAGE_SIZE, Permissions::RW).unwrap();
    let find = |len, flags| X86_64Abi::find_mapping(&memory, 0x1000_0000, len, flags);
    assert_eq!(find(PAGE_SIZE, 0), Some(0x1000_0000));
    assert_eq!(find(1 << 31, 0), Some(0x0040_0000 + PAGE_SIZE));
    assert_eq!(find(1 << 31, 0x40), None);
    assert_eq!(find(PAGE_SIZE, 0x40), Some(1 << 30));
}
