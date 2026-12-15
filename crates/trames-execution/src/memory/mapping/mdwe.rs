// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux memory-deny-write-execute policy belongs to an address space.
//! The zero representation is an unrestricted new address space.
use super::Permissions;

const REFUSE_EXEC_GAIN: u8 = 1;
const NO_INHERIT: u8 = 2;

#[derive(Clone, Copy, Default)]
#[repr(transparent)]
pub struct Mdwe(u8);

impl Mdwe {
    pub fn control(&mut self, a: [u64; 6]) -> Result<u64, u32> {
        if a[2..5] != [0; 3] {
            return Err(22);
        }
        match (a[0] as u32, a[1]) {
            (65, 0 | 1 | 3) => {
                if self.0 != 0 && self.0 != a[1] as u8 {
                    return Err(1);
                }
                self.0 = a[1] as u8;
                Ok(0)
            }
            (66, 0) => Ok(self.0.into()),
            _ => Err(22),
        }
    }
    pub fn inherited(self) -> Self {
        if self.0 & NO_INHERIT != 0 {
            Self::default()
        } else {
            self
        }
    }
    pub fn restricted(self) -> bool {
        self.0 & REFUSE_EXEC_GAIN != 0
    }
    pub fn check_mapping(self, rights: Permissions) -> Result<(), u32> {
        if self.restricted() && rights.write && rights.execute {
            Err(13)
        } else {
            Ok(())
        }
    }
    pub fn allows_change(self, old: Permissions, new: Permissions) -> bool {
        !self.restricted() || !new.execute || old.execute && !new.write
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn policy_is_sticky_and_checks_every_permission_transition() {
        for bits in 0..=4 {
            let mut gate = Mdwe::default();
            let set = |n| [65, n, 0, 0, 0, 0];
            let get = [66, 0, 0, 0, 0, 0];
            if matches!(bits, 2 | 4) {
                assert_eq!(gate.control(set(bits)), Err(22));
                continue;
            }
            assert_eq!(gate.control(set(bits)), Ok(0));
            assert_eq!(gate.control(set(bits)), Ok(0));
            assert_eq!(gate.control(get), Ok(bits));
            assert_eq!(gate.inherited().control(get), Ok(u64::from(bits == 1)));
            if bits != 0 {
                assert_eq!(gate.control(set(0)), Err(1));
                assert_eq!(gate.control(set(bits ^ 2)), Err(1));
            }
            for old in 0u8..8 {
                for new in 0u8..8 {
                    let rights = |n: u8| Permissions {
                        read: n & 1 != 0,
                        write: n & 2 != 0,
                        execute: n & 4 != 0,
                    };
                    assert_eq!(
                        gate.check_mapping(rights(new)).is_ok(),
                        bits == 0 || new & 6 != 6
                    );
                    assert_eq!(
                        gate.allows_change(rights(old), rights(new)),
                        bits == 0 || new & 4 == 0 || new & 2 == 0 && old & 4 != 0
                    );
                }
            }
        }
    }
}
