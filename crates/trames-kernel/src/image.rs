// SPDX-License-Identifier: GPL-3.0-or-later
//! LP64 exec argument admission and initial stack, before replacing an address space.
use alloc::vec::Vec;
pub use trames_kernel_files::limits::DEFAULT_STACK;
use trames_memory::PAGE_SIZE;

/// A new mm replaces the entire old one. Count virtual bytes, including
/// the initial stack, only for a finite RLIMIT_AS. A mapping failure after
/// the executable was accepted is fatal to the issuing thread group.
pub fn fits_space(limit: u64, bytes: impl FnOnce() -> u64) -> bool {
    limit == u64::MAX || bytes() <= limit
}

pub const EXEC_STRING_BYTES: usize = 32 * PAGE_SIZE as usize;
pub const fn argument_bytes(soft: u64) -> usize {
    let quarter = soft / 4;
    let ceiling = DEFAULT_STACK / 4 * 3;
    if quarter < 131072 {
        131072
    } else if quarter > ceiling {
        ceiling as usize
    } else {
        quarter as usize
    }
}

fn budget(soft: u64, argc: usize, envc: usize, filename: Option<&[u8]>) -> Option<usize> {
    let slots = argc.max(1).checked_add(envc)?.checked_mul(8)?;
    let name = filename.map_or(0, |s| s.len() + 1);
    argument_bytes(soft).checked_sub(slots)?.checked_sub(name)
}

/// Count both vectors before reading any strings. Copy envp, then argv, in
/// reverse index order. The sink owns each value and publishes only on success.
pub fn import<E>(
    pointers: [u64; 2],
    soft: u64,
    filename: &[u8],
    mut word: impl FnMut(u64) -> Result<u64, E>,
    mut string: impl FnMut(u64, usize) -> Result<Vec<u8>, E>,
    mut save: impl FnMut(bool, Vec<u8>) -> Result<(), E>,
    error: impl Fn(u32) -> E,
) -> Result<[usize; 2], E> {
    let slot = |base: u64, i: usize| base.checked_add(i as u64 * 8).ok_or_else(|| error(14));
    let mut counts = [0usize; 2];
    for (base, count) in pointers.into_iter().zip(&mut counts) {
        if base == 0 {
            continue;
        }
        while word(slot(base, *count)?)? != 0 {
            if *count == i32::MAX as usize {
                return Err(error(7));
            }
            *count += 1;
        }
    }
    let mut remaining =
        budget(soft, counts[0], counts[1], Some(filename)).ok_or_else(|| error(7))?;
    for v in [1, 0] {
        for i in (0..counts[v]).rev() {
            let at = word(slot(pointers[v], i)?)?;
            let value = string(at, EXEC_STRING_BYTES)?;
            if value.len() >= EXEC_STRING_BYTES {
                return Err(error(7));
            }
            remaining = remaining
                .checked_sub(value.len() + 1)
                .ok_or_else(|| error(7))?;
            save(v == 1, value)?;
        }
    }
    if counts[0] == 0 {
        if remaining == 0 {
            return Err(error(7));
        }
        save(false, Vec::new())?;
        counts[0] = 1;
    }
    Ok(counts)
}

pub struct Entry<'a> {
    pub top: u64,
    pub soft: u64,
    pub filename: Option<&'a [u8]>,
    pub platform: &'a [u8],
    pub ids: [u32; 4],
    pub secure: bool,
    pub capabilities: (u64, u64, Option<u64>),
    pub entry: u64,
    pub interpreter_base: u64,
    pub phdr: Option<u64>,
    pub phnum: u16,
    pub extra: &'a [(u64, u64)],
}

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    Arguments(&'static str),
    Allocation,
}

pub struct Stack {
    pub sp: u64,
    pub bytes: Vec<u8>,
    pub arguments: (u64, u64),
    pub environment: (u64, u64),
    auxiliary: core::ops::Range<usize>,
}
impl Stack {
    pub fn auxv(&self) -> &[u8] {
        &self.bytes[self.auxiliary.clone()]
    }
}

impl Entry<'_> {
    /// The original values must be stable between measurement and packing.
    /// All pointers refer to user addresses. No borrow survives preparation.
    pub fn build<'a>(
        &self,
        argc: usize,
        envc: usize,
        values: impl Iterator<Item = &'a [u8]> + Clone,
        entropy: [u8; 16],
    ) -> Result<Stack, Error> {
        use Error::Arguments;
        if argc == 0 {
            return Err(Arguments("argv[0] is required"));
        }
        let large = Arguments("argument list too long");
        let available = budget(self.soft, argc, envc, self.filename).ok_or(large)?;
        let checked = |s: &[u8]| {
            if s.len() >= EXEC_STRING_BYTES {
                return Err(Arguments("argument string too long"));
            }
            if s.contains(&0) {
                return Err(Arguments("NUL in argv or envp"));
            }
            Ok(s.len() + 1)
        };
        let mut size = 0usize;
        let mut count = 0;
        for value in values.clone() {
            size += checked(value)?;
            count += 1;
            if size > available {
                return Err(Arguments("argument list too long"));
            }
        }
        if count != argc + envc {
            return Err(Arguments("argument count mismatch"));
        }
        let exhausted = || Arguments("argument stack exhausted");
        let filename_bytes = self.filename.map(checked).transpose()?.unwrap_or_default();
        let filename = self
            .top
            .checked_sub(filename_bytes as u64)
            .ok_or_else(exhausted)?;
        let arg_start = filename.checked_sub(size as u64).ok_or_else(exhausted)?;
        let platform = arg_start
            .checked_sub(checked(self.platform)? as u64)
            .ok_or_else(exhausted)?;
        let random = platform.checked_sub(16).ok_or_else(exhausted)?;
        let (hwcap, hwcap2, min_stack) = self.capabilities;
        let [uid, euid, gid, egid] = self.ids;
        let aux = [
            (6, PAGE_SIZE),
            (17, 100),
            (15, platform),
            (16, hwcap),
            (26, hwcap2),
            (27, crate::rseq::FEATURE_SIZE),
            (28, crate::rseq::ALIGN),
            (9, self.entry),
            (7, self.interpreter_base),
            (11, uid as u64),
            (12, euid as u64),
            (13, gid as u64),
            (14, egid as u64),
            (23, u64::from(self.secure)),
            (31, self.filename.map_or(arg_start, |_| filename)),
            (25, random),
        ];
        let mut words = Vec::new();
        words
            .try_reserve_exact(aux.len() + 5 + self.extra.len())
            .map_err(|_| Error::Allocation)?;
        words.extend(aux);
        if let Some(min) = min_stack {
            words.push((51, min));
        }
        if let Some(phdr) = self.phdr {
            words.extend([
                (3, phdr),
                (4, trames_execution::elf::PH_SIZE as u64),
                (5, self.phnum as u64),
            ]);
        }
        words.extend_from_slice(self.extra);
        words.push((0, 0));
        let start = (3 + argc + envc) * 8;
        let end = start + words.len() * 16;
        let sp = random
            .checked_sub(end as u64)
            .map(|v| v & !15)
            .filter(|&v| {
                self.top - v <= (self.soft.saturating_add(PAGE_SIZE - 1) & !(PAGE_SIZE - 1))
            })
            .ok_or_else(exhausted)?;
        let len = (self.top - sp) as usize;
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(len)
            .map_err(|_| Error::Allocation)?;
        bytes.resize(len, 0);
        bytes[..8].copy_from_slice(&(argc as u64).to_le_bytes());
        let mut cursor = arg_start;
        let mut arg_end = arg_start;
        for (i, value) in values.enumerate() {
            let slot = (1 + i + usize::from(i >= argc)) * 8;
            bytes[slot..slot + 8].copy_from_slice(&cursor.to_le_bytes());
            let at = (cursor - sp) as usize;
            bytes[at..at + value.len()].copy_from_slice(value);
            cursor += value.len() as u64 + 1;
            if i + 1 == argc {
                arg_end = cursor;
            }
        }
        for (pair, (key, value)) in bytes[start..end].chunks_exact_mut(16).zip(words) {
            pair[..8].copy_from_slice(&key.to_le_bytes());
            pair[8..].copy_from_slice(&value.to_le_bytes());
        }
        for (address, source) in [
            (random, entropy.as_slice()),
            (platform, self.platform),
            (filename, self.filename.unwrap_or_default()),
        ] {
            let at = (address - sp) as usize;
            bytes[at..at + source.len()].copy_from_slice(source);
        }
        Ok(Stack {
            sp,
            bytes,
            arguments: (arg_start, arg_end),
            environment: (arg_end, filename),
            auxiliary: start..end,
        })
    }
}
