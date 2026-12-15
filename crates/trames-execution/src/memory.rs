// SPDX-License-Identifier: GPL-3.0-or-later
//! Page rights and storage identity at the kernel/executor boundary.
//! Addresses, backing lifetimes and native page-table encodings stay with their owners.

pub mod changes;
pub mod dirty;
pub mod extent;
pub mod mapping;
pub mod maps;
pub mod residency;
pub mod revocation;
pub mod tlb;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    Read,
    Write,
    Execute,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Permissions {
    pub read: bool,
    pub write: bool,
    pub execute: bool,
}

impl Permissions {
    pub const NONE: Self = Self {
        read: false,
        write: false,
        execute: false,
    };
    pub const RW: Self = Self {
        read: true,
        write: true,
        execute: false,
    };
    pub const RX: Self = Self {
        read: true,
        write: false,
        execute: true,
    };
    pub const R: Self = Self {
        read: true,
        write: false,
        execute: false,
    };
    /// Low three bits are the shared software translation encoding.
    #[inline]
    pub const fn bits(self) -> u64 {
        self.read as u64 | ((self.write as u64) << 1) | ((self.execute as u64) << 2)
    }

    #[inline]
    pub const fn allows(self, access: Access) -> bool {
        self.bits() & access.bit() != 0
    }

    /// A read fault may install a translation before COW or write charging.
    /// Translation rights can only narrow the mapped permissions.
    #[inline]
    pub const fn admitted(self, write_ready: bool) -> Self {
        Self {
            write: self.write && write_ready,
            ..self
        }
    }
}

impl Access {
    #[inline]
    pub const fn bit(self) -> u64 {
        match self {
            Self::Read => 1,
            Self::Write => 2,
            Self::Execute => 4,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HardwarePageInfo {
    pub permissions: Permissions,
    pub storage_id: u64,
    pub backing_version: u64,
    pub instruction_revision: (u64, u64),
    pub exclusive: bool,
    /// First writes must enter the existing resident/COW admission boundary.
    pub writable: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translations_never_grant_rights_or_bypass_write_admission() {
        for bits in 0..8 {
            let p = Permissions {
                read: bits & 1 != 0,
                write: bits & 2 != 0,
                execute: bits & 4 != 0,
            };
            assert_eq!(p.bits(), bits);
            for paid in [false, true] {
                let q = p.admitted(paid);
                assert_eq!(q.allows(Access::Read), p.read);
                assert_eq!(q.allows(Access::Write), p.write && paid);
                assert_eq!(q.allows(Access::Execute), p.execute);
            }
        }
    }
}
