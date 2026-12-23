// SPDX-License-Identifier: GPL-3.0-or-later
//! Mapping syscall preflight shared by Hosted and the in-VM kernel.
//! Storage owners supply address placement, accounting and publication.
pub mod mdwe;
use super::Permissions;
use crate::{elf::PAGE_SIZE, Aarch64Abi, GuestAbi, X86_64Abi};

pub trait MappingAbi: GuestAbi {
    const MMAP_FLAGS_EXTRA: u64;
    fn permissions(prot: u64) -> Permissions;
    #[inline(always)]
    fn hint_address(address: u64, _: u64) -> Option<u64> {
        Some(address & !(PAGE_SIZE - 1))
    }
    #[inline(always)]
    fn mapping_fits(address: u64, len: u64) -> bool {
        address < Self::ADDRESS_LIMIT
            && address
                .checked_add(len)
                .is_some_and(|end| end <= Self::ADDRESS_LIMIT)
    }
}
impl MappingAbi for Aarch64Abi {
    const MMAP_FLAGS_EXTRA: u64 = 0;
    #[inline(always)]
    fn permissions(prot: u64) -> Permissions {
        Permissions {
            read: prot & 3 != 0,
            write: prot & 2 != 0,
            execute: prot & 4 != 0,
        }
    }
    // ARM keeps its original Memory range/error validation and hint path.
    #[inline(always)]
    fn mapping_fits(_: u64, _: u64) -> bool {
        true
    }
}
impl MappingAbi for X86_64Abi {
    const MMAP_FLAGS_EXTRA: u64 = 0x40; // MAP_32BIT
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
}

pub fn page_length(len: u64) -> Result<u64, u32> {
    if len == 0 {
        return Err(22);
    }
    len.checked_add(PAGE_SIZE - 1)
        .map(|n| n & !(PAGE_SIZE - 1))
        .ok_or(22)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Request {
    pub len: u64,
    pub flags: u64,
    pub shared: bool,
    pub fixed: bool,
    pub reservation: bool,
}
impl Request {
    pub fn parse<A: MappingAbi>(a: [u64; 6]) -> Result<Self, u32> {
        let len = page_length(a[1]).map_err(|e| if a[1] != 0 { 12 } else { e })?;
        let reservation = a[2] == 0 && a[3] & 0x23 == 0x22;
        let flags = a[3];
        let shared = flags & 3 != 2;
        // Linux currently treats MAP_STACK as an advisory no-op. glibc uses
        // it for thread-stack reservations even when the initial prot is NONE.
        const ALLOWED: u64 = 3
            | 0x10
            | 0x20
            | 0x800
            | 0x1000
            | 0x2000
            | 0x4000
            | 0x8000
            | 0x10000
            | 0x20000
            | 0x100000;
        if a[2] & !7 != 0
            || flags & !(ALLOWED | A::MMAP_FLAGS_EXTRA) != 0
            || flags & 3 == 0
            || !a[5].is_multiple_of(PAGE_SIZE)
        {
            return Err(22);
        }
        if flags & 3 == 3 && flags & 0x20 != 0 {
            return Err(22);
        }
        let fixed = flags & (0x10 | 0x100000) != 0;
        Ok(Self {
            len,
            flags,
            shared,
            fixed,
            reservation,
        })
    }
    /// Hosted checks RLIMIT_AS before validating a fixed destination.
    pub fn validate_fixed<A: MappingAbi>(&self, address: u64) -> Result<(), u32> {
        if self.fixed && !address.is_multiple_of(PAGE_SIZE) {
            return Err(22);
        }
        if self.fixed && !A::mapping_fits(address, self.len) {
            return Err(12);
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AnonymousEdit {
    /// Private anonymous mmap, after address selection and NOREPLACE checks.
    Map {
        permissions: Permissions,
        replace: bool,
    },
    Reserve {
        replace: bool,
    },
    Unmap,
    Protect(Permissions),
    Discard,
}

/// Canonical munmap, mprotect or MADV_DONTNEED. The caller supplies
/// the architecture's untagged start and checks the advice first.
pub fn edit<A: MappingAbi>(
    number: u32,
    start: u64,
    length: u64,
    prot: u64,
) -> Result<Option<(u64, u64, AnonymousEdit)>, u32> {
    if number == 226 && prot & !7 != 0 {
        return Err(22);
    }
    if number == 233 && !start.is_multiple_of(PAGE_SIZE) {
        return Err(22);
    }
    if number != 215 && length == 0 {
        return if start.is_multiple_of(PAGE_SIZE) {
            Ok(None)
        } else {
            Err(22)
        };
    }
    let len = page_length(length).map_err(|error| if number == 226 { 12 } else { error })?;
    if !start.is_multiple_of(PAGE_SIZE) {
        return Err(22);
    }
    if !A::mapping_fits(start, len) {
        return Err(if number == 215 { 22 } else { 12 });
    }
    let edit = match number {
        215 => AnonymousEdit::Unmap,
        226 => AnonymousEdit::Protect(A::permissions(prot)),
        233 => AnonymousEdit::Discard,
        _ => return Err(38),
    };
    Ok(Some((start, len, edit)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preflight_preserves_alignment_limits_and_abi_differences() {
        let args = [0, PAGE_SIZE + 1, 0, 0x22, u64::MAX, 0];
        let req = Request::parse::<Aarch64Abi>(args).unwrap();
        assert!(req.reservation && !req.shared && !req.fixed);
        assert_eq!(req.len, 2 * PAGE_SIZE);
        let mut a = args;
        a[3] |= 0x40;
        assert_eq!(Request::parse::<Aarch64Abi>(a), Err(22));
        assert!(Request::parse::<X86_64Abi>(a).is_ok());
        assert_eq!(X86_64Abi::hint_address(1, 0x40), Some(PAGE_SIZE));
        assert!(!Aarch64Abi::permissions(4).read && X86_64Abi::permissions(4).read);
        a[3] = 0x100022;
        let req = Request::parse::<X86_64Abi>(a).unwrap();
        assert_eq!(req.validate_fixed::<X86_64Abi>(1), Err(22));
        assert_eq!(
            req.validate_fixed::<X86_64Abi>(X86_64Abi::ADDRESS_LIMIT - PAGE_SIZE),
            Err(12)
        );
        for (index, value, errno) in [
            (1, 0, 22),
            (1, u64::MAX, 12),
            (2, 8, 22),
            (3, 0x23, 22),
            (5, 1, 22),
        ] {
            let mut a = args;
            a[index] = value;
            assert_eq!(Request::parse::<X86_64Abi>(a), Err(errno));
        }
    }

    #[test]
    fn control_zero_lengths_and_overflows_are_operation_specific() {
        assert_eq!(edit::<X86_64Abi>(215, 0, 0, 0), Err(22));
        assert_eq!(edit::<X86_64Abi>(226, 0, 0, 0), Ok(None));
        assert_eq!(edit::<X86_64Abi>(226, 0, u64::MAX, 0), Err(12));
        assert_eq!(edit::<X86_64Abi>(233, 0, u64::MAX, 4), Err(22));
        assert_eq!(
            edit::<X86_64Abi>(226, 0, 1, 2),
            Ok(Some((
                0,
                PAGE_SIZE,
                AnonymousEdit::Protect(Permissions::RW)
            )))
        );
    }
}
