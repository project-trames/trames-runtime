// SPDX-License-Identifier: GPL-3.0-or-later
//! Guest syscall entry policy. The embedding owns immutable policy publication
//! and memory access. Only the selected guest ABI supplies the audit identity.
use crate::files::Errno;
#[cfg(test)]
use alloc::vec;
use alloc::vec::Vec;
pub mod control;
pub mod entry;
mod policy;
pub use policy::{Published, Version};

pub const ALLOW: u32 = 0x7fff_0000;
// LOG executes the syscall; this runtime has no Linux audit subsystem.
pub const LOG: u32 = 0x7ffc_0000;
pub const KILL_PROCESS: u32 = 0x8000_0000;
pub const ARCH: u32 = <crate::GuestAbi as trames_execution::SyscallAbi>::AUDIT_ARCH;
const MAX_INSNS: usize = 4096;

#[derive(Clone, Copy)]
pub struct Instruction {
    pub code: u16,
    pub yes: u8,
    pub no: u8,
    pub value: u32,
}
pub struct Filter(Vec<Instruction>);
#[inline(always)]
fn strict_allows(number: u32) -> bool {
    #[cfg(not(feature = "guest-amd64"))]
    {
        matches!(number, 63 | 64 | 93 | 139)
    }
    #[cfg(feature = "guest-amd64")]
    {
        matches!(number, 0 | 1 | 60 | 15)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Verdict {
    value: u32,
    strict: bool,
}
impl Verdict {
    pub fn raw(self) -> u32 {
        self.value
    }
    pub fn fatal_signal(&self) -> i32 {
        if self.strict {
            9
        } else {
            31
        }
    }
    pub fn thread_exit_signal(&self) -> Option<i32> {
        (self.action() == 0).then(|| self.fatal_signal())
    }
    pub fn action(&self) -> u32 {
        self.value & 0xffff_0000
    }
    pub fn data(&self) -> u32 {
        self.value & 0xffff
    }
    pub fn allowed(&self) -> bool {
        matches!(self.value & 0xffff_0000, ALLOW | LOG)
    }
    /// These decisions have no task lifecycle or signal-delivery effects.
    pub fn completed(&self) -> Option<u64> {
        match self.value & 0xffff_0000 {
            0x0005_0000 => Some(0u64.wrapping_sub((self.value & 0xffff).min(4095) as u64)),
            0x7ff0_0000 | 0x7fc0_0000 => Some(0u64.wrapping_sub(38)),
            _ => None,
        }
    }
}
pub fn supports(action: u32) -> bool {
    matches!(
        action,
        0 | KILL_PROCESS | 0x0003_0000 | 0x0005_0000 | 0x7ff0_0000 | LOG | ALLOW
    )
}

/// Programs are immutable and ordered newest first. Equal-priority actions
/// keep the data from the most recent program. No allocation on entry.
pub fn evaluate<'a>(
    strict: bool,
    number: u32,
    pc: u64,
    args: [u64; 6],
    mut filters: impl Iterator<Item = &'a Filter>,
) -> Verdict {
    if strict {
        return Verdict {
            value: if strict_allows(number) { ALLOW } else { 0 },
            strict,
        };
    }
    let Some(first) = filters.next() else {
        return Verdict {
            value: ALLOW,
            strict,
        };
    };
    let mut input = [0u32; 16];
    input[0] = number;
    input[1] = ARCH;
    input[2] = pc as u32;
    input[3] = (pc >> 32) as u32;
    for (i, a) in args.into_iter().enumerate() {
        input[4 + i * 2] = a as u32;
        input[5 + i * 2] = (a >> 32) as u32;
    }

    let mut value = ALLOW;
    for filter in core::iter::once(first).chain(filters) {
        let new = filter.run(&input);
        if ((new & 0xffff_0000) as i32) < ((value & 0xffff_0000) as i32) {
            value = new;
        }
    }
    Verdict { value, strict }
}
impl Filter {
    pub fn instructions(&self) -> usize {
        self.0.len()
    }

    pub fn load(
        address: u64,
        mut read: impl FnMut(u64, &mut [u8]) -> Result<(), Errno>,
    ) -> Result<Self, Errno> {
        let mut header = [0; 16];
        read(address, &mut header)?;
        let n = u16::from_le_bytes(header[..2].try_into().unwrap()) as usize;
        if n == 0 || n > MAX_INSNS {
            return Err(Errno(22));
        }
        let pointer = u64::from_le_bytes(header[8..16].try_into().unwrap());
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(n * 8).map_err(|_| Errno(12))?;
        bytes.resize(n * 8, 0);
        read(pointer, &mut bytes)?;
        let mut code = Vec::new();
        code.try_reserve_exact(n).map_err(|_| Errno(12))?;
        code.extend(bytes.chunks_exact(8).map(|i| Instruction {
            code: u16::from_le_bytes(i[..2].try_into().unwrap()),
            yes: i[2],
            no: i[3],
            value: u32::from_le_bytes(i[4..8].try_into().unwrap()),
        }));
        drop(bytes);
        Self::validate(code)
    }
    pub fn validate(code: Vec<Instruction>) -> Result<Self, Errno> {
        if code.is_empty()
            || code.len() > MAX_INSNS
            || !matches!(code.last().unwrap().code, 0x06 | 0x16)
        {
            return Err(Errno(22));
        }
        let mut initialized = Vec::new();
        initialized
            .try_reserve_exact(code.len())
            .map_err(|_| Errno(12))?;
        initialized.resize(code.len(), None);
        initialized[0] = Some(0u16);
        for (pc, i) in code.iter().enumerate() {
            let mut mask = initialized[pc];
            // A classic instruction has at most two successors. Reuse this
            // fixed array even for the longest permitted program.
            let mut targets = [pc + 1, 0];
            let mut count = 1;
            match i.code {
                0x00 | 0x01 | 0x80 | 0x81 | 0x07 | 0x87 => {}
                0x20 if i.value < 64 && i.value.is_multiple_of(4) => {}
                0x60 | 0x61 if i.value < 16 => {
                    if mask.is_some_and(|m| m & (1 << i.value) == 0) {
                        return Err(Errno(22));
                    }
                }
                0x02 | 0x03 if i.value < 16 => {
                    mask = mask.map(|m| m | (1 << i.value));
                }
                0x04 | 0x0c | 0x14 | 0x1c | 0x24 | 0x2c | 0x4c | 0x44 | 0x54 | 0x5c | 0x6c
                | 0x7c | 0x84 | 0xac | 0xa4 | 0x3c | 0x9c => {}
                0x34 | 0x94 if i.value != 0 => {}
                0x64 | 0x74 if i.value < 32 => {}
                0x05 => {
                    targets[0] = pc
                        .checked_add(i.value as usize)
                        .and_then(|n| n.checked_add(1))
                        .ok_or(Errno(22))?;
                }
                0x15 | 0x1d | 0x25 | 0x2d | 0x35 | 0x3d | 0x45 | 0x4d => {
                    targets = [pc + 1 + i.yes as usize, pc + 1 + i.no as usize];
                    count = 2;
                }
                0x06 | 0x16 => count = 0,
                _ => return Err(Errno(22)),
            }
            for &target in &targets[..count] {
                if target >= code.len() {
                    return Err(Errno(22));
                }
                if let Some(mask) = mask {
                    initialized[target] = Some(initialized[target].map_or(mask, |old| old & mask));
                }
            }
        }
        Ok(Self(code))
    }
    pub fn run(&self, input: &[u32; 16]) -> u32 {
        let (mut a, mut x, mut pc) = (0u32, 0u32, 0usize);
        let mut scratch = [0u32; 16];
        while let Some(i) = self.0.get(pc) {
            pc += 1;
            match i.code {
                0x00 => a = i.value,
                0x01 => x = i.value,
                0x20 => a = input[(i.value / 4) as usize],
                0x80 => a = 64,
                0x81 => x = 64,
                0x60 => a = scratch[i.value as usize],
                0x61 => x = scratch[i.value as usize],
                0x02 => scratch[i.value as usize] = a,
                0x03 => scratch[i.value as usize] = x,
                0x07 => x = a,
                0x87 => a = x,
                0x06 => return i.value,
                0x16 => return a,
                0x05 => pc += i.value as usize,
                c if c & 7 == 4 => {
                    let v = if c & 8 != 0 { x } else { i.value };
                    a = match c & 0xf0 {
                        0x00 => a.wrapping_add(v),
                        0x10 => a.wrapping_sub(v),
                        0x20 => a.wrapping_mul(v),
                        0x30 => {
                            if v == 0 {
                                return 0;
                            } else {
                                a / v
                            }
                        }
                        0x40 => a | v,
                        0x50 => a & v,
                        0x60 => a.checked_shl(v).unwrap_or(0),
                        0x70 => a.checked_shr(v).unwrap_or(0),
                        0x80 => a.wrapping_neg(),
                        0x90 => {
                            if v == 0 {
                                return 0;
                            } else {
                                a % v
                            }
                        }
                        0xa0 => a ^ v,
                        _ => return KILL_PROCESS,
                    };
                }
                c if c & 7 == 5 => {
                    let v = if c & 8 != 0 { x } else { i.value };
                    let yes = match c & 0xf0 {
                        0x10 => a == v,
                        0x20 => a > v,
                        0x30 => a >= v,
                        0x40 => a & v != 0,
                        _ => false,
                    };
                    pc += if yes { i.yes } else { i.no } as usize;
                }
                _ => return KILL_PROCESS,
            }
        }
        KILL_PROCESS
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn op(code: u16, value: u32) -> Instruction {
        Instruction {
            code,
            yes: 0,
            no: 0,
            value,
        }
    }

    fn constant(value: u32) -> Filter {
        Filter::validate(vec![op(6, value)]).unwrap()
    }

    #[test]
    fn strict_uses_the_guest_syscall_table_and_skips_filters() {
        #[cfg(feature = "guest-amd64")]
        let (allowed, foreign) = ([0, 1, 60, 15], 63);
        #[cfg(not(feature = "guest-amd64"))]
        let (allowed, foreign) = ([63, 64, 93, 139], 0);
        let strict = |nr| evaluate(true, nr, 0, [0; 6], core::iter::from_fn(|| panic!()));
        for nr in allowed {
            assert!(strict(nr).allowed());
        }
        let denied = strict(foreign);
        assert_eq!((denied.action(), denied.fatal_signal()), (0, 9));
        assert_eq!(denied.completed(), None);
    }

    #[test]
    fn entry_uses_raw_words_of_the_selected_abi_and_all_six_arguments() {
        let pc = 0x1234_5678_7654_3210;
        let args = core::array::from_fn(|n| 0x1000_0000_0000_0000u64 + (n as u64) * 0x1_0000_0001);
        let arch = if cfg!(feature = "guest-amd64") {
            0xc000003eu32
        } else {
            0xc00000b7
        };
        let mut words = vec![123, arch, 0x7654_3210, 0x1234_5678];
        for n in 0..6 {
            words.extend([n, 0x1000_0000 + n]);
        }
        for (index, word) in words.into_iter().enumerate() {
            let filter = Filter::validate(vec![
                op(0x20, (index * 4) as u32),
                Instruction {
                    yes: 1,
                    ..op(0x15, word)
                },
                op(6, KILL_PROCESS),
                op(6, ALLOW),
            ])
            .unwrap();
            assert!(evaluate(false, 123, pc, args, core::iter::once(&filter)).allowed());
        }
    }

    #[test]
    fn newest_equal_priority_data_wins_and_signed_precedence_is_preserved() {
        let newest = constant(0x0005_ffff);
        let older = constant(0x0005_0002);
        let fatal = constant(KILL_PROCESS);
        let log = constant(LOG);
        let check = |chain: &[&Filter]| evaluate(false, 99, 0, [0; 6], chain.iter().copied());
        assert_eq!(
            check(&[&newest, &older]).completed(),
            Some(0u64.wrapping_sub(4095))
        );
        assert_eq!(check(&[&older, &newest]).data(), 2);
        assert_eq!(check(&[&older, &fatal, &log]).action(), KILL_PROCESS);
        assert!(check(&[&log]).allowed() && check(&[]).allowed());
        assert_eq!(check(&[&fatal]).fatal_signal(), 31);
        assert!(!supports(0x0005_0001));
    }

    #[test]
    fn import_stops_on_invalid_length_or_original_memory_error() {
        for length in [0u16, 4097, 2] {
            let mut reads = Vec::new();
            let result = Filter::load(0x2000, |address, bytes| {
                reads.push((address, bytes.len()));
                if address != 0x2000 {
                    return Err(Errno(14));
                }
                bytes[..2].copy_from_slice(&length.to_le_bytes());
                bytes[8..].copy_from_slice(&0x3000u64.to_le_bytes());
                Ok(())
            });
            if length == 2 {
                assert!(matches!(result, Err(Errno(14))));
                assert_eq!(reads, [(0x2000, 16), (0x3000, 16)]);
            } else {
                assert!(matches!(result, Err(Errno(22))));
                assert_eq!(reads, [(0x2000, 16)]);
            }
        }
    }

    #[test]
    fn validation_checks_all_paths_and_honors_instruction_limit() {
        let mut program = vec![op(0, 1); MAX_INSNS];
        program[MAX_INSNS - 1] = op(6, ALLOW);
        assert!(Filter::validate(program.clone()).is_ok());
        program.push(op(6, ALLOW));
        assert!(Filter::validate(program).is_err());
        let split = Instruction {
            yes: 1,
            ..op(0x15, 0)
        };
        assert!(Filter::validate(vec![split, op(2, 0), op(0x60, 0), op(6, ALLOW)]).is_err());
        assert!(
            Filter::validate(vec![op(2, 0), split, op(2, 0), op(0x60, 0), op(6, ALLOW)]).is_ok()
        );
        assert!(Filter::validate(vec![op(5, u32::MAX), op(6, ALLOW)]).is_err());
    }
}
