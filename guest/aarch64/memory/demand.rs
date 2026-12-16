// SPDX-License-Identifier: GPL-3.0-or-later
//! Resolve cold file pages before crossing a syscall's first effect.
//! Nested descriptors use ordinary guest reads. Payload probing never
//! promotes a COW page, changes a file offset or consumes input. Regular
//! files, sockets and devices resolve the available payload in their continuation.
//! In particular no page wait can retain a descriptor borrow or a lock.
use super::{address, fault_access, read, Access, PAGE_SIZE};
use crate::files;
use trames_kernel::signal::aarch64::FRAME_SIZE;

pub(crate) fn user_fault(va: u64, esr: u64, x0: u64) -> Option<Result<bool, u32>> {
    if !super::resolvable(esr) {
        return None;
    }
    let (_, source) = address::missing(va, 1, fault_access(esr))?;
    let result = files::demand(source, x0, Some((va, esr)));
    if result == Ok(false) && super::fault(va, esr, true) {
        crate::count(1);
    }
    Some(result)
}

// Only the issuing bank may publish a translation. A sibling may have
// discarded, protected or replaced it. Retry with the current PTE and
// never deliver a stale I/O error to a new mapping.
pub(crate) fn finish_fault(va: u64, esr: u64, source: &super::FileFrame, ready: bool) {
    if super::fault(va, esr, true) {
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
        self.bounded_string(at, PAGE_SIZE)
    }
    fn bounded_string(&self, at: u64, limit: u64) -> Check {
        // Only a file-backed page can miss. Don't read the following
        // page of a terminated pathname just because MAX_PATH spans it.
        if at == 0 {
            return Ok(());
        }
        let n = (PAGE_SIZE - at % PAGE_SIZE).min(limit);
        self.input(at, n)?;
        if n == limit || address::missing(at.saturating_add(n), limit - n, Access::Read).is_none() {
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
        self.input(at + n, limit - n)
    }
    fn arguments(&self, n: u32, [a, b, c, d, e, f]: [u64; 6], sp: u64) -> Check {
        use trames_kernel::files::handle;
        use Access::{Read, Write};
        match n {
            217 if d <= 32767 => {
                self.bounded_string(a, 32)?;
                self.string(b)?;
                self.input(c, d)?;
            }
            218 => {
                self.bounded_string(a, 32)?;
                self.string(b)?;
                self.string(c)?;
            }
            219 => match a as u32 {
                1 => self.string(b)?,
                2 if d <= 32767 => self.input(c, d)?,
                10 => {
                    self.bounded_string(c, 32)?;
                    self.string(d)?;
                }
                _ => (),
            },
            5..=16 | 463..=466 => {
                if n >= 463 {
                    if matches!(n, 463 | 464) && (16..=4096).contains(&f) {
                        self.input(e, f)?;
                        if n == 463 {
                            let [value, fields] = self.words(e)?;
                            let size = fields as u32;
                            if size <= 65536 {
                                self.input(value, size.into())?;
                            }
                        }
                    }
                    if n != 465 {
                        self.bounded_string(d, 256)?;
                    }
                    self.string(b)?;
                } else {
                    if !matches!(n, 7 | 10 | 13 | 16) {
                        self.string(a)?;
                    }
                    if !matches!(n, 11..=13) {
                        self.bounded_string(b, 256)?;
                    }
                    if n <= 7 && d <= 65536 {
                        self.input(c, d)?;
                    }
                }
            }
            17 => self.output(a, b.min(4096))?,
            21 if b as u32 != 2 => self.input(d, 16)?,
            22 | 441 => {
                if f == 8 {
                    self.input(e, 8)?;
                }
                if n == 441 {
                    self.input(d, 16)?;
                }
            }
            29 => {
                if b as u32 == 0x5761 && c == 0 {
                    return Ok(());
                }
                if let Some((len, write)) = files::ioctl_buffer(a as u32, b as u32) {
                    self.range(c, len as u64, if write { Write } else { Read })?;
                    if b as u32 == 0x5761 {
                        let [header] = self.words(c)?;
                        if let Ok(n) = trames_kernel::files::pipe::watch::filter_size(header) {
                            self.input(c.saturating_add(8), n as u64)?;
                        }
                    }
                    if b as u32 == files::random::ADD_ENTROPY {
                        let [header] = self.words(c)?;
                        if let Ok(n) = files::random::length(header) {
                            self.input(c.saturating_add(8), n as u64)?;
                        }
                    }
                }
            }
            27 | 33..=35 | 48 | 53 | 54 | 56 | 439 | 452 => self.string(b)?,
            36 => {
                self.string(a)?;
                self.string(c)?;
            }
            37 | 38 | 276 => {
                self.string(b)?;
                self.string(d)?;
            }
            60 => {
                use trames_kernel::files::quota::{decode, Target};
                if let Ok(Target::Device { special, file }) = decode(n, [a, b, c, d, e, f]) {
                    if let Some(at) = file {
                        // A bad quota-file address cannot outrank the device.
                        if let Err(Stop::Park) = self.string(at) {
                            return Err(Stop::Park);
                        }
                    }
                    self.string(special)?;
                }
            }
            39 | 43 | 45 | 49 | 51 | 430 => self.string(a)?,
            437 if (24..=4096).contains(&d) => {
                self.input(c, d)?;
                self.string(b)?;
            }
            428 | 433 => self.string(b)?,
            429 => {
                self.string(b)?;
                self.string(d)?;
            }
            431 => {
                if trames_kernel::files::mount::valid_config(a as u32, b as u32, c, d, e as i32) {
                    if c != 0 {
                        self.string(c)?;
                    }
                    if d != 0 {
                        self.string(d)?;
                    }
                }
            }
            442 if (32..=4096).contains(&e) => {
                self.input(d, e)?;
                self.string(b)?;
            }
            41 => {
                self.string(a)?;
                self.string(b)?;
            }
            40 => {
                for addr in [a, b, c, e] {
                    self.string(addr)?;
                }
            }
            59 => self.output(a, 8)?,
            61 => self.output(b, c)?,
            65 | 66 if c <= 1024 && files::prepare_vectors(a as u32) => self.input(b, c * 16)?,
            // File-to-file transfers retain both original descriptions
            // before importing offsets in their own continuation.
            71 if !files::regular_target(a as u32) => self.input(c, 8)?,
            72 => {
                if a as i32 > 0 {
                    let bytes = files::select_bytes(a as u32);
                    for set in [b, c, d] {
                        self.input(set, bytes)?;
                    }
                }
                self.input(e, 16)?;
                if f != 0 {
                    let [mask, _] = self.words(f)?;
                    self.input(mask, 8)?;
                }
            }
            73 => {
                if b as u32 <= crate::process::nofile() {
                    self.input(a, b as u32 as u64 * 8)?;
                }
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
            264 if handle::valid(e as u32) => self.string(b)?,
            265 => {
                let [header] = self.words(b)?;
                if let Ok(len) = handle::length(header) {
                    if files::can_import(a as u32) {
                        self.input(b.saturating_add(8), len as u64)?;
                    }
                }
            }
            291 if trames_kernel::files::statx::valid(c as u32, d as u32) => {
                self.string(b)?;
                self.output(e, trames_kernel::files::statx::SIZE as u64)?;
            }
            86 => {
                self.input(c, 32)?;
                self.output(d, 32)?;
            }
            87 => self.output(b, 32)?,
            88 => {
                if c != 0 {
                    use trames_kernel::files::times::UTIME_OMIT;
                    let [_, access, _, modify] = self.words(c)?;
                    if access as i64 == UTIME_OMIT && modify as i64 == UTIME_OMIT {
                        return Ok(());
                    }
                }
                self.string(b)?;
            }
            90 | 91 => {
                self.input(a, 4)?;
                let mut version = [0; 4];
                read(a, &mut version).map_err(|_| Stop::Invalid)?;
                let len = match u32::from_le_bytes(version) {
                    0x1998_0330 => 12,
                    0x2007_1026 | 0x2008_0522 => 24,
                    _ => {
                        self.output(a, 4)?;
                        return Ok(());
                    }
                };
                self.input(a, 8)?;
                if n == 90 {
                    self.output(b, len)?
                } else {
                    self.input(b, len)?
                }
            }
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
            102 => self.output(b, 32)?,
            103 => {
                if b != 0 {
                    self.input(b, 32)?;
                }
                if c != 0 {
                    self.output(c, 32)?;
                }
            }
            113 | 114 => self.output(b, 16)?,
            153 if a != 0 => self.output(a, 32)?,
            165 if trames_kernel::usage::Scope::parse(a as i32).is_ok() => self.output(b, 144)?,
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
            435 if (64..=4096).contains(&b) => {
                self.input(a, b)?;
                let [flags, pidfd, child, parent] = self.words::<4>(a)?;
                if flags & 0x1000 != 0 {
                    self.output(pidfd, 4)?
                }
                if flags & 0x100000 != 0 {
                    self.output(parent, 4)?
                }
                if flags & 0x1200000 != 0 {
                    self.output(child, 4)?
                }
            }
            139 => self.input(sp, FRAME_SIZE as u64)?,
            142 if matches!(
                crate::power::request([a, b, c, d, e, f]),
                Ok(trames_kernel::power::Request::RestartWithCommand)
            ) =>
            {
                self.bounded_string(d, crate::power::MAX_COMMAND as u64)?
            }
            148 | 150 => {
                for out in [a, b, c] {
                    self.output(out, 4)?;
                }
            }
            158 => {
                let count = crate::process::group_count();
                if a as i32 >= count as i32 {
                    self.output(b, count as u64 * 4)?;
                }
            }
            159 if a as u32 <= crate::process::MAX_GROUPS => self.input(b, a as u32 as u64 * 4)?,
            118 => self.input(b, 4)?,
            119 => self.input(c, 4)?,
            121 => self.output(b, 4)?,
            127 => self.output(b, 16)?,
            274 => {
                self.input(b, 4)?;
                let mut bytes = [0; 4];
                read(b, &mut bytes).map_err(|_| Stop::Invalid)?;
                let size = u32::from_le_bytes(bytes) as u64;
                if size == 0 || (48..=4096).contains(&size) {
                    self.input(b, size.max(48))?;
                } else {
                    self.output(b, 4)?;
                }
            }
            275 if (48..=4096).contains(&(c as u32)) => self.output(b, 48)?,
            122 => self.input(c, u64::from((b as u32).min(8)))?,
            123 if b as u32 >= 8 && b as u32 & 7 == 0 => self.output(c, 8)?,
            168 => {
                self.output(a, 4)?;
                self.output(b, 4)?;
            }
            160 => self.output(a, 390)?,
            279 if trames_kernel::files::memfd::validate_flags(b as u32).is_ok() => {
                self.bounded_string(a, (trames_kernel::files::memfd::NAME_MAX + 1) as u64)?
            }
            179 => self.output(a, trames_kernel::system_info::SIZE as u64)?,
            170 | 171 if crate::process::sys_admin() => {
                if let Some(n) = trames_kernel::query::uts_length(b) {
                    self.input(a, n as u64)?;
                }
            }
            163 => self.output(b, 16)?,
            164 => self.input(b, 16)?,
            167 if matches!(a, 2 | 37) => self.output(b, 4)?,
            167 if a as u32 == 15 => {
                self.bounded_string(b, trames_kernel::task::name::LEN as u64 - 1)?
            }
            167 if a as u32 == 16 => self.output(b, trames_kernel::task::name::LEN as u64)?,

            167 if a == 40 => self.output(b, 8)?,
            167 if a == 0x4155_5856 && d | e == 0 => {
                self.output(b, c.min(super::AUX_BYTES as u64))?
            }
            167 if a == 0x5356_4d41 && b == 0 => self.bounded_string(e, 80)?,
            169 => {
                self.output(a, 16)?;
                self.output(b, 8)?;
            }
            199 => self.output(d, 8)?,
            200 | 203 => self.input(b, c.min(128))?,
            202 | 204 | 205 | 242 => {
                self.input(c, 4)?;
                self.output(b, 110)?;
            }
            208 if b == 1 && c == 26 && e == 16 => {
                let [count, ptr] = self.words::<2>(d)?;
                let count = count & 0xffff;
                if count <= 4096 {
                    self.input(ptr, count * 8)?
                }
            }
            208 => self.input(d, e.min(16))?,
            209 if b == 1 && c == 26 => {
                self.input(e, 4)?;
                let mut count = [0; 4];
                read(e, &mut count).map_err(|_| Stop::Invalid)?;
                self.output(d, u64::from(u32::from_le_bytes(count).min(4096)) * 8)?;
            }
            209 => {
                self.input(e, 4)?;
                self.output(d, 16)?;
            }
            220 => {
                self.output(c, 4)?;
                self.output(e, 4)?;
            }
            221 => {
                self.string(a)?;
                crate::exec::vectors(
                    [b, c],
                    crate::process::stack_limit(),
                    &[],
                    |at, bytes| {
                        self.input(at, bytes.len() as u64)?;
                        read(at, bytes).map_err(|_| Stop::Invalid)
                    },
                    Stop::Error,
                    |_, _| Ok(()),
                )?;
            }
            240 => self.input(d, 128)?,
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
    prepared(Probe(args[0]).arguments(number, args, sp))
}

pub(crate) fn prepare_input(x0: u64, at: u64, len: usize) -> Result<bool, u32> {
    if !address::has_cold() {
        return Ok(false);
    }
    prepared(Probe(x0).input(at, len as u64))
}

fn prepared(result: Check) -> Result<bool, u32> {
    match result {
        Ok(()) | Err(Stop::Invalid) => Ok(false),
        Err(Stop::Park) => Ok(true),
        Err(Stop::Error(e)) => Err(e),
    }
}
