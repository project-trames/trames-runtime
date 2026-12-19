// SPDX-License-Identifier: GPL-3.0-or-later
//! Statically selected ELF64 loading; the guest interpreter performs dynamic relocation.
#![no_std]
#![cfg_attr(test, recursion_limit = "512")]
extern crate alloc;
use alloc::vec::Vec;
#[cfg(test)]
use alloc::{string::String, vec};
use core::fmt;
mod input;
pub use input::{Input, Source};
mod load;
use core::marker::PhantomData;
pub use load::{ImageLoader, LoaderFor};
pub use trames_execution::{Aarch64Abi, GuestAbi, X86_64Abi};
pub type Loader = LoaderFor<Aarch64Abi>;
pub type LoadedElf = LoadedElfFor<Aarch64Abi>;

// Keep the low 4 GiB available for runtimes with compressed heap/image pointers
// (notably ART). This is a guest virtual address, not reserved resident memory.
pub const INTERPRETER_BASE: u64 = 0x7000_0000_0000;
use trames_memory::{MappingFileInfo, Memory, MemoryError, Permissions, PAGE_SIZE};

pub use trames_execution::elf::MAX_ELF_SIZE;
use trames_execution::elf::{Error as PlanError, Header, Layout, LoadPlan};
#[cfg(test)]
use trames_execution::elf::{EH_SIZE, PH_SIZE};
const _: () = assert!(PAGE_SIZE == trames_execution::elf::PAGE_SIZE);

impl From<PlanError> for ElfError {
    fn from(error: PlanError) -> Self {
        match error {
            PlanError::Invalid(s) => Self::Invalid(s),
            PlanError::Unsupported(s) => Self::Unsupported(s),
            PlanError::SegmentMapping(s) => Self::SegmentMapping(s),
            PlanError::Interpreter(n) => Self::Interpreter(n),
            PlanError::Allocation => Self::Memory(MemoryError::Limit),
        }
    }
}

#[derive(Debug)]
pub enum ElfError {
    Invalid(&'static str),
    Unsupported(&'static str),
    SegmentMapping(&'static str),
    Interpreter(u32),
    Memory(MemoryError),
}
impl fmt::Display for ElfError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(s) => write!(f, "invalid ELF: {s}"),
            Self::SegmentMapping(s) => write!(f, "cannot map ELF image: {s}"),
            Self::Unsupported(s) => write!(f, "unsupported ELF: {s}"),
            Self::Interpreter(n) => write!(f, "guest ELF interpreter: Linux errno {n}"),
            Self::Memory(e) => e.fmt(f),
        }
    }
}
impl core::error::Error for ElfError {}
impl From<MemoryError> for ElfError {
    fn from(e: MemoryError) -> Self {
        Self::Memory(e)
    }
}

/// Loaded image identity remains a type through initial stack construction.
/// ```compile_fail
/// use trames_elf::{LoadedElf, LoadedElfFor, X86_64Abi};
/// fn arm_image(image: LoadedElfFor<X86_64Abi>) -> LoadedElf { image }
/// ```
pub struct LoadedElfFor<A: GuestAbi> {
    pub abi: PhantomData<A>,
    pub memory: Memory,
    pub entry: u64,
    pub phdr: Option<u64>,
    pub phnum: u16,
    pub start_entry: u64,
    pub interpreter_base: u64,
    pub code: (u64, u64),
    pub data: (u64, u64),
    pub brk_base: u64,
}
#[cfg(test)]
mod load_tests;

mod blocking;
pub use blocking::*;

pub fn interpreter(bytes: &[u8]) -> Result<Option<&[u8]>, ElfError> {
    interpreter_for::<Aarch64Abi>(bytes)
}

/// Validate the original header and identify an input which must be accepted
/// before segment mappings start. Shared with the synchronous loader's parser.
pub fn interpreter_for<A: GuestAbi>(bytes: &[u8]) -> Result<Option<&[u8]>, ElfError> {
    Ok(Header::<A>::parse(bytes, 0x4000_0000)?.interpreter)
}
struct ImageWork {
    plan: LoadPlan,
    index: usize,
    mapped: bool,
    recorded: bool,
    written: usize,
    protected: u8,
}
impl ImageWork {
    fn new<A: GuestAbi>(memory: &Memory, header: Header<'_, A>) -> Result<Self, ElfError> {
        let plan = header.loads()?;
        // Overlap within this image has already been resolved. A separately
        // placed PIE interpreter must not replace the main image.
        if plan.layout.bias != 0 && plan.loads.iter().any(|s| !memory.is_free(s.base, s.size)) {
            return Err(ElfError::SegmentMapping("dynamic image address collision"));
        }
        Ok(Self {
            plan,
            index: 0,
            mapped: false,
            recorded: false,
            written: 0,
            protected: 0,
        })
    }
    fn run(
        &mut self,
        bytes: &mut Input<'_>,
        memory: &mut Memory,
        file: Option<&MappingFileInfo>,
    ) -> Result<(), ElfError> {
        while let Some(s) = self.plan.loads.get(self.index) {
            if !self.mapped {
                // Only the prefix guaranteed to come entirely from the file
                // may fault later. The final partial page can have BSS over
                // nonzero file bytes and must remain a private zero-padded copy.
                let full = (s.bytes as u64 & !(PAGE_SIZE - 1)).min(s.file_pages);
                if full != 0 {
                    if let Some(source) = bytes.mapping(s.offset as u64)? {
                        memory.map_linear(s.base, full, source, false, s.file, true)?;
                        self.written = full as usize;
                    }
                }
                let tail = s.size - self.written as u64;
                if tail != 0 {
                    let start = s.base + self.written as u64;
                    match memory.map(start, tail, Permissions::RW) {
                        Err(MemoryError::Overlap(_)) => {
                            memory.map_fixed(start, tail, Permissions::RW)?
                        }
                        other => other?,
                    }
                } else {
                    self.protected = 2;
                }
                self.mapped = true;
            }
            let file_pages = s.file_pages;
            if file_pages != 0 && !self.recorded {
                if let Some(file) = file {
                    memory.record_image_file(s.base, file_pages, s.offset as u64, file.clone());
                }
                self.recorded = true;
            }
            while self.written < s.bytes {
                let count = (s.bytes - self.written).min(PAGE_SIZE as usize);
                let at = s.offset + self.written;
                memory.write(
                    s.base + self.written as u64,
                    bytes.segment(at..at + count, s.file_end())?,
                )?;
                self.written += count;
            }
            let (permissions, anonymous) = (s.file, s.anonymous);
            if file_pages == s.size || anonymous == permissions {
                if self.protected == 0 {
                    memory.protect(s.base, s.size, permissions)?;
                    self.protected = 2;
                }
            } else {
                if self.protected == 0 && file_pages != 0 {
                    memory.protect(s.base, file_pages, permissions)?;
                }
                if self.protected == 0 {
                    self.protected = 1;
                }
                if self.protected == 1 {
                    memory.protect(s.base + file_pages, s.size - file_pages, anonymous)?;
                    self.protected = 2;
                }
            }
            if file_pages != 0 && s.implicit_read {
                memory.report_write_only(s.base, file_pages, true);
            }
            self.index += 1;
            self.mapped = false;
            self.recorded = false;
            self.written = 0;
            self.protected = 0;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn image() -> Vec<u8> {
        let mut b = vec![0; 124];
        b[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
        b[16..18].copy_from_slice(&2u16.to_le_bytes());
        b[18..20].copy_from_slice(&183u16.to_le_bytes());
        b[20..24].copy_from_slice(&1u32.to_le_bytes());
        b[24..32].copy_from_slice(&0x1078u64.to_le_bytes());
        b[32..40].copy_from_slice(&64u64.to_le_bytes());
        b[52..54].copy_from_slice(&64u16.to_le_bytes());
        b[54..56].copy_from_slice(&56u16.to_le_bytes());
        b[56..58].copy_from_slice(&1u16.to_le_bytes());
        b[64..68].copy_from_slice(&1u32.to_le_bytes());
        b[68..72].copy_from_slice(&5u32.to_le_bytes());
        b[80..88].copy_from_slice(&0x1000u64.to_le_bytes());
        b[96..104].copy_from_slice(&124u64.to_le_bytes());
        b[104..112].copy_from_slice(&256u64.to_le_bytes());
        b[112..120].copy_from_slice(&4096u64.to_le_bytes());
        b
    }
    #[test]
    fn sparse_payload_wait_retains_the_header_and_original_source() {
        use alloc::sync::Arc;
        use core::ops::Range;
        const FAR: usize = 32 << 30;
        struct Sparse {
            wait: Arc<trames_memory::PageWait>,
            started: bool,
        }
        impl Source for Sparse {
            fn read(&mut self, range: Range<usize>) -> Result<Vec<u8>, ElfError> {
                if range == (0..4096) {
                    assert!(!self.started, "reissued metadata");
                    self.started = true;
                    let mut bytes = image();
                    bytes[72..80].copy_from_slice(&FAR.to_le_bytes());
                    bytes.resize(4096, 0);
                    return Ok(bytes);
                }
                assert_eq!(range, FAR..FAR + 124);
                if !self.wait.ready() {
                    return Err(self.wait.fault(FAR as u64).into());
                }
                Ok(vec![0x42; 124])
            }
        }
        let wait = Arc::new(trames_memory::PageWait::default());
        let mut input = Input::file(
            FAR + 4096,
            Sparse {
                wait: wait.clone(),
                started: false,
            },
        )
        .unwrap();
        input.prepare::<Aarch64Abi>().unwrap();
        let mut loader =
            Loader::from_inputs(input, 4096, None, None, trames_memory::ADDRESS_LIMIT).unwrap();
        assert!(loader.run().unwrap().is_none());
        assert!(Arc::ptr_eq(loader.wait().unwrap(), &wait));
        assert!(loader.run().unwrap().is_none());
        wait.finish();
        let image = loader.run().unwrap().unwrap();
        assert_eq!(image.memory.fetch_u32(image.entry).unwrap(), 0x42424242);
        assert_eq!(image.memory.read_u64(0x1080).unwrap(), 0);
    }

    #[test]
    fn overlapping_loads_keep_prefix_suffix_and_partial_bss() {
        let mut bytes = image();
        bytes.resize(4 * 4096, 0);
        bytes[56..58].copy_from_slice(&2u16.to_le_bytes());
        bytes[24..32].copy_from_slice(&0x1100u64.to_le_bytes());
        bytes[96..104].copy_from_slice(&8193u64.to_le_bytes());
        bytes[104..112].copy_from_slice(&16384u64.to_le_bytes());
        let pos = EH_SIZE + PH_SIZE;
        bytes[pos..pos + 4].copy_from_slice(&1u32.to_le_bytes());
        bytes[pos + 4..pos + 8].copy_from_slice(&2u32.to_le_bytes());
        for (field, value) in [
            (8, 12288u64),
            (16, 8192),
            (32, 4096),
            (40, 4096),
            (48, 4096),
        ] {
            bytes[pos + field..pos + field + 8].copy_from_slice(&value.to_le_bytes());
        }
        bytes[4096] = 12;
        bytes[8192..8194].copy_from_slice(&[57, 89]);
        bytes[12288] = 42;
        let mut loaded = load(&bytes, 4 * 4096).unwrap();
        assert_eq!(loaded.memory.virtual_bytes(), 16384);
        assert_eq!(loaded.memory.read_array::<4>(0x1000).unwrap(), *b"\x7fELF");
        assert_eq!(loaded.memory.read_array::<1>(0x2000).unwrap(), [42]);
        loaded.memory.write(0x2000, &[91]).unwrap();
        assert!(loaded.memory.fetch_u32(0x2000).is_err());
        assert_eq!(loaded.memory.read_array::<2>(0x3000).unwrap(), [57, 0]);
        assert!(loaded.memory.write(0x3000, &[0]).is_err());
        assert_eq!(loaded.memory.read_array::<1>(0x4000).unwrap(), [0]);
        loaded.memory.write(0x4000, &[1]).unwrap();
    }
    #[test]
    fn loads_permissions_zero_fill_and_phdr() {
        let e = load(&image(), 4096).unwrap();
        assert_eq!(e.entry, 0x1078);
        assert_eq!(e.phdr, Some(0x1040));
        assert_eq!(e.memory.read_u64(0x1080).unwrap(), 0);
        assert_eq!(e.memory.fetch_u32(e.entry).unwrap(), 0);
    }
    #[test]
    fn page_aligned_file_prefix_and_bss_have_distinct_provenance() {
        let mut b = image();
        b[52..54].fill(0);
        b[72..80].copy_from_slice(&120u64.to_le_bytes());
        b[80..88].copy_from_slice(&0x1078u64.to_le_bytes());
        b[96..104].copy_from_slice(&4u64.to_le_bytes());
        b[104..112].copy_from_slice(&(2 * PAGE_SIZE).to_le_bytes());
        let file = MappingFileInfo {
            device: 1,
            inode: 7,
            path: b"/image".as_slice().into(),
            path_mount: None,
        };
        let e =
            load_with_files(&b, 4 * PAGE_SIZE as usize, Some(&file), |_| unreachable!()).unwrap();
        assert_eq!(e.memory.read_array::<4>(0x1000).unwrap(), *b"\x7fELF");
        assert_eq!(e.phdr, Some(0x1040));
        let report = e.memory.memory_report().maps();
        let maps = core::str::from_utf8(&report).unwrap();
        let line = maps.lines().find(|l| l.ends_with("/image")).unwrap();
        let (start, end) = line
            .split_whitespace()
            .next()
            .unwrap()
            .split_once('-')
            .unwrap();
        assert_eq!(u64::from_str_radix(start, 16), Ok(0x1000));
        assert_eq!(u64::from_str_radix(end, 16), Ok(0x2000));
        assert_eq!(maps.matches("/image").count(), 1);
    }

    #[test]
    fn pie_program_headers_keep_the_original_mapping_with_file_page_aliases() {
        const DYNAMIC_BASE: u64 = 0x4000_0000;
        let mut main = image();
        main.resize(0x1000, 0);
        main[16..18].copy_from_slice(&3u16.to_le_bytes());
        main[24..32].copy_from_slice(&0x4600u64.to_le_bytes());
        main[56..58].copy_from_slice(&6u16.to_le_bytes());
        // Like the Android HAL launcher: distinct 16-KiB-aligned PT_LOADs
        // all have file offsets in the first 4-KiB page. Their page prefixes
        // contain complete aliases of the program header table.
        let headers = [
            (
                6u32,
                4u32,
                0x40u64,
                0x40u64,
                6 * PH_SIZE as u64,
                6 * PH_SIZE as u64,
                8u64,
            ),
            (3, 4, 0x300, 0x300, 16, 16, 1),
            (1, 4, 0, 0, 0x600, 0x600, 0x4000),
            (1, 5, 0x600, 0x4600, 0x200, 0x200, 0x4000),
            (1, 6, 0x800, 0x8800, 0x200, 0x1800, 0x4000),
            (2, 6, 0x800, 0x8800, 0x100, 0x100, 8),
        ];
        for (i, (kind, flags, offset, address, filesz, memsz, align)) in
            headers.into_iter().enumerate()
        {
            let pos = EH_SIZE + i * PH_SIZE;
            main[pos..pos + 4].copy_from_slice(&kind.to_le_bytes());
            main[pos + 4..pos + 8].copy_from_slice(&flags.to_le_bytes());
            for (field, value) in [
                (8, offset),
                (16, address),
                (24, address),
                (32, filesz),
                (40, memsz),
                (48, align),
            ] {
                main[pos + field..pos + field + 8].copy_from_slice(&value.to_le_bytes());
            }
        }
        main[0x300..0x310].copy_from_slice(b"/lib/ld-test.so\0");
        main[0x800..0x808].copy_from_slice(&1u64.to_le_bytes());
        let mut loader = image();
        loader[16..18].copy_from_slice(&3u16.to_le_bytes());
        let loaded =
            load_with_interpreter(&main, 16 * PAGE_SIZE as usize, |_| Ok(loader.clone())).unwrap();
        assert_eq!(loaded.phdr, Some(DYNAMIC_BASE + 0x40));
        // Preserve the mmap-visible prefixes: fixing auxv must not remove them.
        for address in [DYNAMIC_BASE, DYNAMIC_BASE + 0x4000, DYNAMIC_BASE + 0x8000] {
            assert_eq!(loaded.memory.read_array::<4>(address).unwrap(), *b"\x7fELF");
        }
        let load_bias = loaded.phdr.unwrap() - 0x40;
        assert_eq!(load_bias, DYNAMIC_BASE);
        assert_eq!(loaded.memory.read_u64(load_bias + 0x8800).unwrap(), 1);
    }

    #[test]
    fn executable_page_prefix_is_an_entry_and_retains_file_bytes() {
        let mut b = image();
        b[72..80].copy_from_slice(&120u64.to_le_bytes());
        b[80..88].copy_from_slice(&0x1078u64.to_le_bytes());
        b[96..104].copy_from_slice(&4u64.to_le_bytes());
        b[24..32].copy_from_slice(&0x1000u64.to_le_bytes());
        let loaded = load(&b, 4096).unwrap();
        assert_eq!(loaded.start_entry, 0x1000);
        assert_eq!(loaded.memory.read_array::<4>(0x1000).unwrap(), *b"\x7fELF");
    }
    #[test]
    fn rejects_truncation_and_malformed_segments() {
        for end in 0..EH_SIZE + PH_SIZE {
            assert!(load(&image()[..end], 4096).is_err(), "prefix {end}");
        }
        let mut b = image();
        b[96..104].copy_from_slice(&257u64.to_le_bytes());
        assert!(load(&b, 4096).is_err());
        b = image();
        b[80..88].copy_from_slice(&u64::MAX.to_le_bytes());
        assert!(load(&b, 4096).is_err());
        b = image();
        b[112..120].copy_from_slice(&3u64.to_le_bytes());
        assert!(load(&b, 4096).is_err());
        b = image();
        b[24..32].copy_from_slice(&0x1001u64.to_le_bytes());
        assert!(load(&b, 4096).is_err());
        b = image();
        b[68..72].copy_from_slice(&4u32.to_le_bytes());
        assert!(load(&b, 4096).is_err());
    }
    #[test]
    fn rejects_dynamic_elf_and_memory_exhaustion() {
        let mut b = image();
        b[16..18].copy_from_slice(&1u16.to_le_bytes());
        assert!(load(&b, 4096).is_err());
        b = image();
        b[64..68].copy_from_slice(&3u32.to_le_bytes());
        assert!(load(&b, 4096).is_err());
        assert!(matches!(
            load(&image(), 0),
            Err(ElfError::Memory(MemoryError::Limit))
        ));
    }

    #[test]
    fn bss_segment_may_have_file_offset_beyond_eof() {
        let mut b = image();
        b[72..80].copy_from_slice(&0x10000u64.to_le_bytes());
        b[96..104].copy_from_slice(&0u64.to_le_bytes());
        let e = load(&b, 4096).unwrap();
        assert_eq!(e.memory.read_u64(0x1000).unwrap(), 0);
        assert_eq!(e.phdr, None);
    }

    #[test]
    fn mutated_headers_never_panic() {
        // Exercise every bit in a valid seed with a small allocation ceiling.
        let seed = image();
        for byte in 0..seed.len() {
            for bit in 0..8 {
                let mut mutated = seed.clone();
                mutated[byte] ^= 1 << bit;
                let _ = load(&mutated, 8192);
            }
        }
    }

    #[test]
    fn pie_load_bias_and_interpreter_metadata_are_distinct() {
        let mut main = image();
        main.resize(210, 0);
        main[16..18].copy_from_slice(&3u16.to_le_bytes());
        main[56..58].copy_from_slice(&2u16.to_le_bytes());
        main[96..104].copy_from_slice(&210u64.to_le_bytes());
        main[24..32].copy_from_slice(&0x10b0u64.to_le_bytes());
        main[120..124].copy_from_slice(&3u32.to_le_bytes());
        main[128..136].copy_from_slice(&192u64.to_le_bytes());
        let path = b"/lib/ld-test.so\0";
        main[152..160].copy_from_slice(&(path.len() as u64).to_le_bytes());
        main[192..192 + path.len()].copy_from_slice(path);
        let mut loader = image();
        loader[16..18].copy_from_slice(&3u16.to_le_bytes());
        let mut e = load_with_interpreter(&main, 12288, |p| {
            assert_eq!(p, &path[..path.len() - 1]);
            Ok(loader.clone())
        })
        .unwrap();
        assert_eq!(e.entry, 0x400010b0);
        assert_eq!(e.start_entry, INTERPRETER_BASE + 0x1078);
        assert_eq!(e.interpreter_base, INTERPRETER_BASE);
        assert_eq!(e.phdr, Some(0x40001040));
        assert_eq!(e.brk_base, 0x40002000);
        assert_eq!(e.code, (0x40001000, 0x40001000 + 210));
        assert_eq!(e.data, e.code);
        // ART boot images and compressed-reference heaps may occupy this range.
        e.memory
            .map(0x7000_1000, PAGE_SIZE, Permissions::RW)
            .unwrap();
        e.memory.write(0x7000_1078, &42u64.to_le_bytes()).unwrap();
        assert_eq!(e.memory.read_u64(0x7000_1078).unwrap(), 42);
        // The interpreter starts even when AT_ENTRY falls outside the main image.
        main[24..32].copy_from_slice(&0u64.to_le_bytes());
        let interpreted = load_with_interpreter(&main, 8192, |_| Ok(loader.clone())).unwrap();
        assert_eq!(interpreted.entry, 0x4000_0000);
        assert_eq!(interpreted.start_entry, INTERPRETER_BASE + 0x1078);

        main[192] = b'x';
        load_with_interpreter(&main, 8192, |name| {
            assert_eq!(name, b"xlib/ld-test.so");
            Ok(loader.clone())
        })
        .unwrap();

        // An invalid segment in main cannot hide an earlier interpreter error.
        main[72..80].copy_from_slice(&1u64.to_le_bytes());
        assert!(matches!(
            load_with_interpreter(&main, 8192, |_| Err(ElfError::Interpreter(2))),
            Err(ElfError::Interpreter(2))
        ));
        assert!(matches!(
            load_with_interpreter(&main, 8192, |_| Ok(vec![0; 64])),
            Err(ElfError::Interpreter(80))
        ));
        assert!(matches!(
            load_with_interpreter(&main, 8192, |_| Ok(loader.clone())),
            Err(ElfError::SegmentMapping(_))
        ));
        main[72..80].copy_from_slice(&0u64.to_le_bytes());
        loader[72..80].copy_from_slice(&1u64.to_le_bytes());
        assert!(matches!(
            load_with_interpreter(&main, 8192, |_| Ok(loader.clone())),
            Err(ElfError::SegmentMapping(_))
        ));
    }
}
