// SPDX-License-Identifier: GPL-3.0-or-later
//! Import scheduling inputs completely before selecting or updating a task.
use crate::{
    files::abi::Extensible,
    user_access::{Cursor, Failure, UserMemory},
};
use trames_shared::cpu_set::CpuSet;
#[derive(Debug)]
pub enum Input {
    None,
    Priority(i32),
    Affinity(CpuSet),
    Attribute(FairAttr),
    SizeError,
}
#[derive(Default)]
pub struct Import {
    cursor: Cursor,
    scalar: [u8; 8],
    mask_bytes: usize,
    wide: alloc::vec::Vec<u8>,
    attr: Extensible<48>,
}
impl Import {
    pub fn new(cpus: usize) -> Self {
        Self {
            mask_bytes: CpuSet::bytes(cpus.max(1)),
            ..Self::default()
        }
    }
    pub fn progress<M: UserMemory>(
        &mut self,
        number: u32,
        args: [u64; 6],
        memory: &mut M,
    ) -> Result<Input, Failure<M::Fault>> {
        self.read(number, args, |at, bytes| memory.load(at, bytes))
    }
    pub(crate) fn read<F>(
        &mut self,
        number: u32,
        args: [u64; 6],
        mut read: impl FnMut(u64, &mut [u8]) -> Result<(), Failure<F>>,
    ) -> Result<Input, Failure<F>> {
        match number {
            118 | 119 => {
                let pointer = if number == 118 { args[1] } else { args[2] };
                if pointer == 0
                    || (args[0] as u32 as i32) < 0
                    || number == 119 && (args[1] as u32 as i32) < 0
                {
                    return Err(Failure::Error(22));
                }
                self.cursor
                    .load_with(pointer, &mut self.scalar[..4], read)?;
                Ok(Input::Priority(i32::from_le_bytes(
                    self.scalar[..4].try_into().unwrap(),
                )))
            }
            121 if args[1] == 0 || (args[0] as u32 as i32) < 0 => Err(Failure::Error(22)),
            122 => {
                let count = (args[1] as u32 as usize).min(self.mask_bytes.max(8));
                let bytes = if count <= self.scalar.len() {
                    &mut self.scalar[..count]
                } else {
                    self.wide.resize(count, 0);
                    &mut self.wide[..]
                };
                self.cursor.load_with(args[2], bytes, read)?;
                Ok(Input::Affinity(CpuSet::from_bytes(bytes)))
            }
            123 if (args[1] as u32 as usize) < self.mask_bytes.max(8)
                || args[1] as u32 & 7 != 0 =>
            {
                Err(Failure::Error(22))
            }
            274 => {
                if args[1] == 0 || (args[0] as u32 as i32) < 0 || args[2] as u32 != 0 {
                    return Err(Failure::Error(22));
                }
                let Some(bytes) = self.attr.read(
                    args[1],
                    0,
                    FairAttr::SIZE as usize,
                    |at, bytes| self.cursor.load_with(at, bytes, &mut read),
                    || Failure::Error(14),
                )?
                else {
                    return Ok(Input::SizeError);
                };
                FairAttr::decode(bytes).map_err(Failure::Error)
            }
            275 => {
                if args[1] == 0
                    || (args[0] as u32 as i32) < 0
                    || !(FairAttr::SIZE..=4096).contains(&(args[2] as u32))
                    || args[3] as u32 != 0
                {
                    return Err(Failure::Error(22));
                }
                Ok(Input::None)
            }
            _ => Ok(Input::None),
        }
    }
}
// Linux sched_attr version 0. Newer zero-filled tails are accepted so callers
// built with utilization-clamp fields can still use the supported fair policies.
#[derive(Debug)]
pub struct FairAttr {
    pub policy: Option<u32>,
    pub reset: Option<bool>,
    pub nice: Option<i32>,
    pub priority: u32,
}
impl FairAttr {
    pub const SIZE: u32 = 48;

    fn decode(bytes: &[u8; 48]) -> Result<Input, u32> {
        let word = |i: usize| u32::from_le_bytes(bytes[i..i + 4].try_into().unwrap());
        let flags = u64::from_le_bytes(bytes[8..16].try_into().unwrap());
        const RESET: u64 = 1;
        const KEEP_POLICY: u64 = 8;
        const KEEP_PARAMS: u64 = 16;
        if flags & !(RESET | KEEP_POLICY | KEEP_PARAMS) != 0 {
            return Err(22);
        }
        let policy = (flags & KEEP_POLICY == 0).then(|| word(4));
        if policy == Some(6) {
            let value = |i: usize| u64::from_le_bytes(bytes[i..i + 8].try_into().unwrap());
            let (runtime, deadline, period) = (value(24), value(32), value(40));
            return Err(
                if runtime < 1024
                    || runtime > deadline
                    || (period != 0 && deadline > period)
                    || deadline as i64 <= 0
                    || (period as i64) < 0
                {
                    22
                } else {
                    95
                },
            );
        }
        if (word(4) as i32) < 0 {
            return Err(22);
        }
        Ok(Input::Attribute(Self {
            policy,
            reset: Some(flags & RESET != 0),
            nice: (flags & KEEP_PARAMS == 0).then(|| (word(16) as i32).clamp(-20, 19)),
            priority: word(20),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn wide_affinity_caps_import_at_possible_bytes_and_keeps_a_faulted_prefix() {
        let mut op = Import::new(257);
        let args = [0, 4096, 0x1ff0, 0, 0, 0];
        let first = op.read(122, args, |at, bytes| {
            if at == 0x2000 {
                return Err(Failure::Page(at));
            }
            assert_eq!((at, bytes.len()), (0x1ff0, 16));
            bytes.fill(0);
            bytes[8] = 1;
            Ok(())
        });
        assert!(matches!(first, Err(Failure::Page(0x2000))));
        let result = op.read::<()>(122, args, |at, bytes| {
            assert_eq!((at, bytes.len()), (0x2000, 24));
            bytes.fill(0);
            bytes[16] = 1;
            Ok(())
        });
        assert!(matches!(result, Ok(Input::Affinity(set)) if set.list()=="64,256"));
        for size in [0, 8, 32, 39, 41] {
            assert!(matches!(
                Import::new(257).read::<()>(123, [0, size, 0, 0, 0, 0], |_, _| panic!()),
                Err(Failure::Error(22))
            ));
        }
        assert!(matches!(
            Import::new(257).read::<()>(123, [0, 40, 0, 0, 0, 0], |_, _| panic!()),
            Ok(Input::None)
        ));
    }
    #[test]
    fn page_sized_attr_resumes_inside_unknown_tail_without_reimporting_prefix() {
        let args = [0, 0x1fc0, 0, 0, 0, 0];
        let mut op = Import::default();
        let first = op.read(274, args, |at, bytes| {
            bytes.fill(0);
            match at {
                0x1fc0 => {
                    bytes[..4].copy_from_slice(&4096u32.to_le_bytes());
                    if bytes.len() == 48 {
                        bytes[16] = 11;
                    }
                }
                0x1ff0 => assert_eq!(bytes.len(), 16),
                0x2000 => return Err(Failure::Page(at)),
                _ => panic!(),
            }
            Ok(())
        });
        assert!(matches!(first, Err(Failure::Page(0x2000))));
        let mut next = 0x2000;
        let result = op.read::<()>(274, args, |at, bytes| {
            assert_eq!(at, next);
            next += bytes.len() as u64;
            bytes.fill(0);
            Ok(())
        });
        assert_eq!(next, 0x2fc0);
        assert!(matches!(
            result,
            Ok(Input::Attribute(FairAttr { nice: Some(11), .. }))
        ));
    }

    #[test]
    fn zero_size_and_priority_use_original_abi_and_short_masks_zero_extend() {
        let a = [0, 0x1000, 0, 0, 0, 0];
        let attr = Import::default().read::<()>(274, a, |_, bytes| {
            assert!(matches!(bytes.len(), 4 | 48));
            bytes.fill(0);
            Ok(())
        });
        assert!(matches!(attr, Ok(Input::Attribute(_))));
        assert!(matches!(
            Import::default().read::<()>(275, a, |_, _| panic!()),
            Err(Failure::Error(22))
        ));
        assert!(matches!(
            Import::default().read::<()>(118, a, |_, b| {
                b.copy_from_slice(&7i32.to_le_bytes());
                Ok(())
            }),
            Ok(Input::Priority(7))
        ));
        let args = [0, 3, 0x1fff, 0, 0, 0];
        let mut mask = Import::default();
        assert!(matches!(
            mask.read(122, args, |at, b| {
                if at == 0x2000 {
                    return Err(Failure::Page(()));
                }
                b[0] = 5;
                Ok(())
            }),
            Err(Failure::Page(()))
        ));
        let result = mask.read::<()>(122, args, |at, b| {
            assert_eq!(at, 0x2000);
            b.copy_from_slice(&[2, 3]);
            Ok(())
        });
        assert!(matches!(
            result,
            Ok(Input::Affinity(mask)) if mask == 0x030205
        ));
    }
}
