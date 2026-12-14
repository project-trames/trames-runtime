// SPDX-License-Identifier: GPL-3.0-or-later
//! Resolve cold file pages before crossing a syscall's first effect.
//! Nested descriptors use ordinary guest reads. Payload probing never
//! promotes a COW page, changes a file offset or consumes input. Regular
//! files and pipes resolve the available payload in their continuation.
//! In particular no page wait can retain a descriptor borrow or a lock.
use super::{address, fault_access, read, Access, PAGE_SIZE};
use crate::files;
use trames_kernel::signal::aarch64::FRAME_SIZE;

pub(crate) fn user_fault(va: u64, esr: u64, x0: u64) -> Option<Result<bool, u32>> {
    if !matches!(esr & 63, 7 | 15) {
        return None;
    }
    let (_, source) = address::missing(va, 1, fault_access(esr))?;
    let result = files::demand(source, x0, Some((va, esr)));
    if result == Ok(false) && super::fault(va, esr) {
        crate::count(1);
    }
    Some(result)
}

// Only the issuing bank may publish a translation. A sibling may have
// discarded, protected or replaced it. Retry with the current PTE and
// never deliver a stale I/O error to a new mapping.
pub(crate) fn finish_fault(va: u64, esr: u64, source: &super::FileFrame, ready: bool) {
    if super::fault(va, esr) {
        crate::count(1);
    } else if !ready
        && address::missing(va, 1, fault_access(esr)).is_some_and(|(_, file)| file == *source)
    {
        crate::process::fault(7, 2, va);
    }
}

enum Stop {
    Park,
    Error(u32),
    Invalid,
}
type Check<T = ()> = Result<T, Stop>;

struct Probe(u64);
impl Probe {
    fn range(&self, at: u64, len: u64, access: Access) -> Check {
        let mut start = at;
        let end = at.saturating_add(len);
        while let Some((va, source)) = address::missing(start, end - start, access) {
            if files::demand(source, self.0, None).map_err(Stop::Error)? {
                return Err(Stop::Park);
            }
            start = (va / PAGE_SIZE + 1) * PAGE_SIZE;
            if start >= end {
                break;
            }
        }
        Ok(())
    }
    fn input(&self, at: u64, len: u64) -> Check {
        self.range(at, len, Access::Read)
    }
    fn output(&self, at: u64, len: u64) -> Check {
        self.range(at, len, Access::Write)
    }
    fn words<const N: usize>(&self, at: u64) -> Check<[u64; N]> {
        self.input(at, 8 * N as u64)?;
        let mut words = [[0u8; 8]; N];
        read(at, words.as_flattened_mut()).map_err(|_| Stop::Invalid)?;
        Ok(words.map(u64::from_le_bytes))
    }
    fn string(&self, at: u64) -> Check {
        // Only a file-backed page can miss. Don't read the following
        // page of a terminated pathname just because MAX_PATH spans it.
        if at == 0 {
            return Ok(());
        }
        let n = PAGE_SIZE - at % PAGE_SIZE;
        self.input(at, n)?;
        if n == PAGE_SIZE
            || address::missing(at.saturating_add(n), PAGE_SIZE - n, Access::Read).is_none()
        {
            return Ok(());
        }
        let mut buf = [0u8; 128];
        let mut done = 0;
        while done < n {
            let len = (n - done).min(128) as usize;
            read(at + done, &mut buf[..len]).map_err(|_| Stop::Invalid)?;
            if buf[..len].contains(&0) {
                return Ok(());
            }
            done += len as u64;
        }
        self.input(at + n, PAGE_SIZE - n)
    }
    fn argv(&self, at: u64) -> Check {
        if at != 0 {
            for i in 0..crate::exec::MAX_ITEMS as u64 {
                let [addr] = self.words(at.saturating_add(i * 8))?;
                if addr == 0 {
                    break;
                }
                self.string(addr)?;
            }
        }
        Ok(())
    }
    fn vectors(&self, at: u64, n: u64, access: Access) -> Check {
        if n > 1024 {
            return Ok(());
        }
        let mut left = 0x7ffff000;
        for i in 0..n {
            let [base, len] = self.words(at.saturating_add(i * 16))?;
            let bytes = len.min(left);
            self.range(base, bytes, access)?;
            left -= bytes;
        }
        Ok(())
    }
    fn message(&self, at: u64, access: Access) -> Check {
        let [name, size, iov, count, control, len, _] = self.words(at)?;
        self.vectors(iov, count, access)?;
        self.range(name, (size as u32).min(110) as u64, access)?;
        self.range(control, len.min(65536), access)
    }
    fn arguments(&self, n: u32, [a, b, c, d, e, f]: [u64; 6], sp: u64) -> Check {
        use Access::{Read, Write};
        match n {
            17 => self.output(a, b.min(4096))?,
            21 => self.input(d, 16)?,
            22 | 441 => {
                self.output(b, (c as u32 as u64).min(64) * 16)?;
                self.input(e, 8)?;
                if n == 441 {
                    self.input(d, 16)?;
                }
            }
            29 => {
                self.input(c, 64)?;
                self.output(c, 64)?;
            }
            33..=35 | 48 | 56 | 439 => self.string(b)?,
            36 => {
                self.string(a)?;
                self.string(c)?;
            }
            37 | 38 | 276 => {
                self.string(b)?;
                self.string(d)?;
            }
            45 | 49 => self.string(a)?,
            59 => self.output(a, 8)?,
            63..=68 if files::deferred(a as u32) => {
                if matches!(n, 65 | 66) && c <= 1024 {
                    self.input(b, c * 16)?;
                }
            }
            61 | 63 | 67 => self.output(b, c)?,
            64 | 68 => self.input(b, c)?,
            65 | 66 => self.vectors(b, c, if n == 65 { Write } else { Read })?,
            71 => self.input(c, 8)?,
            72 => {
                for set in [b, c, d] {
                    self.input(set, 8)?;
                }
                self.input(e, 16)?;
                if f != 0 {
                    let [mask, _] = self.words(f)?;
                    self.input(mask, 8)?;
                }
            }
            73 => {
                self.input(a, b.min(64) * 8)?;
                self.input(c, 16)?;
                self.input(d, 8)?;
            }
            74 => self.input(b, 8)?,
            78 => {
                self.string(b)?;
                self.output(c, d.min(4096))?;
            }
            79 => {
                self.string(b)?;
                self.output(c, 128)?;
            }
            80 => self.output(b, 128)?,
            86 => {
                self.input(c, 32)?;
                self.output(d, 32)?;
            }
            87 => self.output(b, 32)?,
            95 => {
                self.output(c, 128)?;
                self.output(e, 144)?;
            }
            96 => self.output(a, 4)?,
            98 => {
                self.input(a, 4)?;
                self.input(d, 16)?;
                self.input(e, 4)?;
            }
            99 => self.input(a, 24)?,
            100 => {
                self.output(b, 8)?;
                self.output(c, 8)?;
            }
            101 => {
                self.input(a, 16)?;
                self.output(b, 16)?;
            }
            113 => self.output(b, 16)?,
            115 => {
                self.input(c, 16)?;
                self.output(d, 16)?;
            }
            132 => {
                self.input(a, 24)?;
                self.output(b, 24)?;
                if a != 0 {
                    let [base, flags, size] = self.words(a)?;
                    if flags & 2 == 0 {
                        let top = base.saturating_add(size);
                        let len = size.min(FRAME_SIZE as u64 + 16);
                        self.output(top - len, len)?;
                    }
                }
            }
            133 => self.input(a, 8)?,
            134 | 135 => {
                let len = if n == 134 { 32 } else { 8 };
                self.input(b, len)?;
                self.output(c, len)?;
            }
            138 => self.input(c, 128)?,
            139 => self.input(sp, FRAME_SIZE as u64)?,
            160 => self.output(a, 390)?,
            163 => self.output(b, 16)?,
            164 => self.input(b, 16)?,
            169 => {
                self.output(a, 16)?;
                self.output(b, 8)?;
            }
            199 => self.output(d, 8)?,
            200 | 203 => self.input(b, c.min(110))?,
            202 | 204 | 205 | 242 => {
                self.input(c, 4)?;
                self.output(b, 110)?;
            }
            206 => {
                self.input(b, c)?;
                self.input(e, f.min(110))?;
            }
            207 => {
                self.output(b, c)?;
                self.input(f, 4)?;
                self.output(e, 110)?;
            }
            208 => self.input(d, e.min(16))?,
            209 => {
                self.input(e, 4)?;
                self.output(d, 16)?;
            }
            211 | 212 => self.message(b, if n == 211 { Read } else { Write })?,
            220 => {
                self.output(c, 4)?;
                self.output(e, 4)?;
            }
            221 => {
                self.string(a)?;
                self.argv(b)?;
                self.argv(c)?;
            }
            240 => self.input(d, 128)?,
            243 | 269 => {
                if n == 243 {
                    self.input(e, 16)?;
                }
                for i in 0..c.min(1024) {
                    let at = b.saturating_add(i * 64);
                    self.message(at, if n == 269 { Read } else { Write })?;
                    self.output(at.saturating_add(56), 4)?;
                }
            }
            260 => {
                self.output(b, 4)?;
                self.output(d, 144)?;
            }
            261 => {
                self.input(c, 16)?;
                self.output(d, 16)?;
            }
            278 => self.output(a, b)?,
            293 => self.input(a, 32)?,
            _ => {}
        }
        Ok(())
    }
}

pub(crate) fn prepare(number: u32, args: [u64; 6], sp: u64) -> Result<bool, u32> {
    if !address::has_cold() {
        return Ok(false);
    }
    match Probe(args[0]).arguments(number, args, sp) {
        Ok(()) | Err(Stop::Invalid) => Ok(false),
        Err(Stop::Park) => Ok(true),
        Err(Stop::Error(e)) => Err(e),
    }
}
