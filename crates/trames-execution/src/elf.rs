// SPDX-License-Identifier: GPL-3.0-or-later
//! ELF64 input and page layout at the guest ABI boundary. No filesystem,
//! allocator or page-table owner is required to validate an image.
use crate::{memory::Permissions, GuestAbi};
use core::marker::PhantomData;

#[cfg(any(test, feature = "elf-input"))]
mod loads;
#[cfg(any(test, feature = "elf-input"))]
mod metadata;
#[cfg(any(test, feature = "elf-input"))]
pub use loads::{Load, LoadPlan};
#[cfg(any(test, feature = "elf-input"))]
pub use metadata::Metadata;

pub const PAGE_SIZE: u64 = 4096;
pub const EH_SIZE: usize = 64;
pub const PH_SIZE: usize = 56;
/// Linux file offsets are signed. On supported 64-bit targets the final
/// partial page can still be rounded up in usize without overflowing.
pub const MAX_ELF_SIZE: usize = isize::MAX as usize;

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    Invalid(&'static str),
    Unsupported(&'static str),
    SegmentMapping(&'static str),
    Interpreter(u32),
    Allocation,
}

pub struct Layout {
    pub entry: u64,
    pub bias: u64,
    pub end: u64,
    pub code: (u64, u64),
    pub data: (u64, u64),
    pub phdr: Option<u64>,
    pub phoff: usize,
    pub phend: usize,
    pub phnum: u16,
}

#[derive(Clone, Copy, Debug)]
pub struct Segment {
    pub offset: usize,
    pub filesz: usize,
    pub memsz: u64,
    pub permissions: Permissions,
    pub base: u64,
    pub size: u64,
}

fn u16_at(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes(
        bytes[offset..offset + 2]
            .try_into()
            .expect("validated header"),
    )
}
fn u32_at(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(
        bytes[offset..offset + 4]
            .try_into()
            .expect("validated header"),
    )
}
fn u64_at(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(
        bytes[offset..offset + 8]
            .try_into()
            .expect("validated header"),
    )
}

impl Segment {
    /// mmap exposes the prefix of the first file page and the last page
    /// up to EOF. BSS starts exactly at p_filesz when present. The third
    /// result is the page-rounded number of file-backed bytes.
    pub fn file_range(&self, len: usize) -> (usize, usize, u64) {
        if self.filesz == 0 {
            return (0, 0, 0);
        }
        let start = self.offset & !(PAGE_SIZE as usize - 1);
        let file_end = self.offset + self.filesz;
        let rounded = file_end.next_multiple_of(PAGE_SIZE as usize);
        let end = if self.memsz == self.filesz as u64 {
            rounded
        } else {
            file_end
        }
        .min(len);
        (start, end, (rounded - start) as u64)
    }
    /// Complete anonymous BSS pages use brk protections. Partial BSS
    /// tails retain the file mapping's permissions.
    pub fn protections<A: GuestAbi>(&self) -> (Permissions, Permissions) {
        let p = self.permissions;
        (
            Permissions {
                read: p.read || p.write || A::ELF_IMPLICIT_READ && p.execute,
                ..p
            },
            Permissions {
                execute: p.execute,
                ..Permissions::RW
            },
        )
    }
}

pub struct Header<'a, A: GuestAbi> {
    headers: &'a [u8],
    length: usize,
    entry: u64,
    abi: PhantomData<A>,
    /// ET_DYN or PT_DYNAMIC. Static-only deployments can reject both.
    pub dynamic: bool,
    bias: u64,
    phoff: usize,
    phend: usize,
    phnum: u16,
    pub interpreter: Option<&'a [u8]>,
}
impl<'a, A: GuestAbi> Header<'a, A> {
    pub fn parse(bytes: &'a [u8], dynamic_bias: u64) -> Result<Self, Error> {
        Self::parse_with(bytes.len(), dynamic_bias, |range| bytes.get(range))
    }

    /// Validate metadata without making the full image resident. The reader
    /// supplies only the ELF header, program headers and optional PT_INTERP.
    /// All ranges are file-relative and checked before invoking the reader.
    pub fn parse_with(
        length: usize,
        dynamic_bias: u64,
        mut read: impl FnMut(core::ops::Range<usize>) -> Option<&'a [u8]>,
    ) -> Result<Self, Error> {
        use Error::{Invalid, Unsupported};
        if !(EH_SIZE..=MAX_ELF_SIZE).contains(&length) {
            return Err(Invalid("file size"));
        }
        let mut part = |range: core::ops::Range<usize>| {
            let n = range.len();
            read(range)
                .filter(|b| b.len() == n)
                .ok_or(Invalid("short metadata read"))
        };
        let bytes = part(0..EH_SIZE)?;
        if &bytes[..4] != b"\x7fELF" {
            return Err(Invalid("magic"));
        }
        if bytes[4] != 2 || bytes[5] != 1 || bytes[6] != 1 {
            return Err(Unsupported("requires ELF64 little-endian version 1"));
        }
        let kind = u16_at(bytes, 16);
        let bias = match kind {
            2 => 0,
            3 => dynamic_bias,
            _ => return Err(Unsupported("requires ET_EXEC or ET_DYN")),
        };
        if u16_at(bytes, 18) != A::ELF_MACHINE {
            return Err(Unsupported("machine does not match selected guest ABI"));
        }
        if u32_at(bytes, 20) != 1 {
            return Err(Invalid("header version"));
        }
        if u32_at(bytes, 48) != 0 {
            return Err(Invalid("e_flags must be zero"));
        }
        let phoff =
            usize::try_from(u64_at(bytes, 32)).map_err(|_| Invalid("program header offset"))?;
        let phnum = u16_at(bytes, 56);
        if u16_at(bytes, 54) != PH_SIZE as u16
            || phnum == 0
            || phnum as usize * PH_SIZE > 65536
            || phoff < EH_SIZE
        {
            return Err(Invalid("program header table"));
        }
        let phend = phoff
            .checked_add(phnum as usize * PH_SIZE)
            .filter(|&end| end <= length)
            .ok_or(Invalid("truncated program headers"))?;
        let entry = u64_at(bytes, 24);
        let bytes = part(phoff..phend)?;
        let mut dynamic = kind == 3;
        let mut interpreter = None;
        for pos in (0..bytes.len()).step_by(PH_SIZE) {
            let ty = u32_at(bytes, pos);
            dynamic |= ty == 2;
            if ty != 3 {
                continue;
            }
            if interpreter.is_some() {
                return Err(Invalid("duplicate PT_INTERP"));
            }
            let offset = usize::try_from(u64_at(bytes, pos + 8))
                .map_err(|_| Invalid("interpreter offset"))?;
            let size = usize::try_from(u64_at(bytes, pos + 32))
                .map_err(|_| Invalid("interpreter size"))?;
            let end = offset
                .checked_add(size)
                .filter(|&e| e <= length)
                .ok_or(Invalid("interpreter range"))?;
            if !(2..=4096).contains(&size) {
                return Err(Invalid("interpreter size"));
            }
            let path = part(offset..end)?;
            if path[size - 1] != 0 {
                return Err(Invalid("interpreter path"));
            }
            let name = path.split(|&c| c == 0).next().unwrap();
            if name.is_empty() {
                return Err(Error::Interpreter(13));
            }
            interpreter = Some(name);
        }
        Ok(Self {
            headers: bytes,
            entry,
            length,
            abi: PhantomData,
            dynamic,
            bias,
            phoff,
            phend,
            phnum,
            interpreter,
        })
    }

    /// Raise a nonzero ET_DYN bias to the highest aligned position below
    /// an exclusive limit. Include BSS in the footprint. The caller's
    /// original bias is the lower bound. Final validation stays in plan().
    pub fn place_high(&mut self, limit: u64, alignment: u64) -> Result<u64, Error> {
        use Error::{Invalid, SegmentMapping};
        if self.bias == 0 || !alignment.is_power_of_two() {
            return Err(Invalid("relocatable image placement"));
        }
        let mut align = alignment.max(PAGE_SIZE);
        let mut end = 0;
        for header in self.headers.chunks_exact(PH_SIZE) {
            if u32_at(header, 0) != 1 {
                continue;
            }
            let length = u64_at(header, 40);
            let required = u64_at(header, 48);
            if required > 1 && !required.is_power_of_two() {
                return Err(Invalid("segment alignment"));
            }
            align = align.max(required);
            if length != 0 {
                end = end.max(
                    u64_at(header, 16)
                        .checked_add(length)
                        .ok_or(SegmentMapping("segment address range"))?,
                );
            }
        }
        let ceiling = limit.min(A::ADDRESS_LIMIT) & !(PAGE_SIZE - 1);
        self.bias = ceiling
            .checked_sub(end)
            .map(|last| last & !(align - 1))
            .filter(|&bias| bias >= self.bias && end != 0)
            .ok_or(SegmentMapping("no space for relocatable image"))?;
        Ok(self.bias)
    }

    /// Collect tentative segments in program-header order. Commit mappings
    /// only after the entire plan succeeds, including entry validation.
    pub fn plan(self, mut visit: impl FnMut(Segment)) -> Result<Layout, Error> {
        use Error::{Invalid, SegmentMapping};
        let Self {
            headers: bytes,
            length,
            entry,
            bias,
            phoff,
            phend,
            ..
        } = self;
        let entry = entry
            .checked_add(bias)
            .ok_or(SegmentMapping("entry overflow"))?;
        let mut phdr = None;
        let mut entry_mapped = false;
        let mut image_end = None;
        let mut code = (u64::MAX, 0u64);
        let mut data = (0u64, 0u64);
        for pos in (0..bytes.len()).step_by(PH_SIZE) {
            if u32_at(bytes, pos) != 1 {
                continue;
            }
            let flags = u32_at(bytes, pos + 4);
            if flags & !7 != 0 {
                return Err(Invalid("PT_LOAD flags"));
            }
            let offset =
                usize::try_from(u64_at(bytes, pos + 8)).map_err(|_| Invalid("segment offset"))?;
            let address = u64_at(bytes, pos + 16)
                .checked_add(bias)
                .ok_or(SegmentMapping("segment bias overflow"))?;
            let filesz =
                usize::try_from(u64_at(bytes, pos + 32)).map_err(|_| Invalid("segment size"))?;
            let memsz = u64_at(bytes, pos + 40);
            let align = u64_at(bytes, pos + 48);
            if filesz as u64 > memsz {
                return Err(SegmentMapping("p_filesz exceeds p_memsz"));
            }
            if filesz != 0
                && offset
                    .checked_add(filesz)
                    .is_none_or(|end| end > length.next_multiple_of(PAGE_SIZE as usize))
            {
                return Err(Invalid("segment outside file"));
            }
            if filesz != 0 && address % PAGE_SIZE != offset as u64 % PAGE_SIZE {
                return Err(SegmentMapping("segment page offset"));
            }
            if align > 1 && (!align.is_power_of_two() || address % align != offset as u64 % align) {
                return Err(Invalid("segment alignment"));
            }
            let end = address
                .checked_add(memsz)
                .filter(|&end| address < A::ADDRESS_LIMIT && end <= A::ADDRESS_LIMIT)
                .ok_or(SegmentMapping("segment address range"))?;
            // Linux binfmt_elf records file-backed ends, excluding the BSS tail.
            let file_end = address + filesz as u64;
            code.0 = code.0.min(address);
            if flags & 1 != 0 {
                code.1 = code.1.max(file_end);
            }
            data.0 = data.0.max(address);
            data.1 = data.1.max(file_end);
            if memsz == 0 {
                continue;
            }
            let base = address & !(PAGE_SIZE - 1);
            let page_end = end
                .checked_add(PAGE_SIZE - 1)
                .ok_or(SegmentMapping("page range"))?
                & !(PAGE_SIZE - 1);
            let permissions = Permissions {
                read: flags & 4 != 0,
                write: flags & 2 != 0,
                execute: flags & 1 != 0,
            };
            entry_mapped |= permissions.execute && (base..page_end).contains(&entry);
            image_end = Some(page_end.max(image_end.unwrap_or(0)));
            let segment = Segment {
                offset,
                filesz,
                memsz,
                permissions,
                base,
                size: page_end - base,
            };
            // The first surviving full program table supplies AT_PHDR.
            // A later fixed mapping may replace it. A second mapping of
            // the same file prefix at a different bias is just an alias.
            if phdr.is_some_and(|p| (base..page_end).contains(&p)) {
                phdr = None;
            }
            if phdr.is_none() && filesz != 0 {
                let (start, stop, _) = segment.file_range(length);
                if start <= phoff && phend <= stop {
                    phdr = Some(base + (phoff - start) as u64);
                }
            }
            visit(segment);
        }
        // PT_INTERP supplies the first instruction. The main entry is AT_ENTRY
        // data for that loader, including executables with no main entry point.
        if self.interpreter.is_none()
            && (!entry.is_multiple_of(A::INSTRUCTION_ALIGNMENT) || !entry_mapped)
        {
            return Err(Invalid("entry is not aligned inside an executable mapping"));
        }
        let end = image_end.ok_or(Invalid("no load segments"))?;
        Ok(Layout {
            entry,
            end,
            code,
            data,
            bias,
            phoff,
            phend,
            phnum: self.phnum,
            phdr,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Aarch64Abi;

    fn loader(ph: &[u8], bias: u64) -> Header<'_, Aarch64Abi> {
        Header {
            headers: ph,
            length: 4096,
            entry: 0,
            abi: PhantomData,
            dynamic: true,
            bias,
            phoff: EH_SIZE,
            phend: EH_SIZE + ph.len(),
            phnum: (ph.len() / PH_SIZE) as u16,
            interpreter: None,
        }
    }

    #[test]
    fn top_down_interpreter_includes_bss_and_honors_largest_alignment() {
        let mut ph = [0; 2 * PH_SIZE];
        for (i, h) in ph.chunks_exact_mut(PH_SIZE).enumerate() {
            h[0] = 1;
            h[4] = 5;
            h[16..24].copy_from_slice(&(i as u64 * 0x200000).to_le_bytes());
            h[32..40].copy_from_slice(&1024u64.to_le_bytes());
            h[40..48].copy_from_slice(&0x12000u64.to_le_bytes());
            h[48..56].copy_from_slice(&(4096u64 << (9 * i)).to_le_bytes());
        }
        let mut header = loader(&ph, 0x3f0000);
        let bias = header.place_high(0x811fff, 65536).unwrap();
        assert_eq!(bias, 0x400000);
        let plan = header.plan(|_| {}).unwrap();
        assert_eq!(plan.entry, bias);
        assert_eq!(plan.end, bias + 0x212000);
    }

    #[test]
    fn high_placement_rejects_overlap_overflow_bad_alignment_and_fixed_addresses() {
        let mut ph = [0; PH_SIZE];
        ph[0] = 1;
        ph[40] = 1;
        assert!(loader(&ph, 0).place_high(0x800000, 65536).is_err());
        assert!(loader(&ph, 0x800000).place_high(0x800fff, 65536).is_err());
        ph[48] = 3;
        assert!(loader(&ph, 0x400000).place_high(0x800000, 65536).is_err());
        ph[48] = 0;
        ph[16..24].copy_from_slice(&u64::MAX.to_le_bytes());
        assert!(loader(&ph, 0x400000).place_high(0x800000, 65536).is_err());
    }
}
